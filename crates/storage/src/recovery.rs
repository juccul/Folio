//! Recovery never overwrites the source. Healthy snapshots are preferred;
//! salvage copies independently readable documents into a fresh database.
use super::*;
use std::collections::HashSet;

pub fn snapshots(root: &Path) -> Result<Vec<PathBuf>> {
    let mut entries = std::fs::read_dir(root)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                n.starts_with("notes.recovery-")
                    && (n.ends_with(".sqlite3") || n.ends_with(".sqlite3.gz"))
            })
        })
        .collect::<Vec<_>>();
    entries.sort();
    entries.reverse();
    Ok(entries)
}
fn read_only(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    Ok(conn)
}
fn materialize_snapshot(snapshot: &Path, destination: &Path) -> Result<()> {
    if snapshot
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".sqlite3.gz"))
    {
        use flate2::read::GzDecoder;
        let input = std::fs::File::open(snapshot)?;
        let mut dec = GzDecoder::new(std::io::BufReader::new(input));
        let mut output = std::fs::File::create(destination)?;
        std::io::copy(&mut dec, &mut output)?;
    } else {
        std::fs::copy(snapshot, destination)?;
    }
    Ok(())
}
fn healthy(path: &Path) -> bool {
    if path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".sqlite3.gz"))
    {
        let tmp = std::env::temp_dir().join(format!("folio-snap-check-{}.sqlite3", Id::new_v4()));
        let ok = materialize_snapshot(path, &tmp).is_ok()
            && read_only(&tmp)
                .and_then(|c| {
                    Ok(c.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))?)
                })
                .is_ok_and(|s| s == "ok");
        let _ = std::fs::remove_file(&tmp);
        return ok;
    }
    read_only(path)
        .and_then(|c| Ok(c.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))?))
        .is_ok_and(|s| s == "ok")
}
#[derive(Debug, Serialize, Deserialize)]
pub struct RecoveryReport {
    pub destination: PathBuf,
    pub snapshot: Option<PathBuf>,
    pub recovered_notes: usize,
    pub issues: Vec<String>,
}

pub fn recover(root: &Path) -> Result<RecoveryReport> {
    let destination = root.parent().unwrap_or(root).join(format!(
        "folio-recovered-{}-{}",
        now_ms(),
        Id::new_v4()
    ));
    std::fs::create_dir(&destination)?;
    let mut report = RecoveryReport {
        destination: destination.clone(),
        snapshot: None,
        recovered_notes: 0,
        issues: vec![],
    };
    let recovered = (|| {
        let snapshot = snapshots(root)?.into_iter().find(|p| healthy(p));
        let database = destination.join("notes.sqlite3");
        if let Some(snapshot) = snapshot {
            materialize_snapshot(&snapshot, &database)?;
            let store = Store::open(&database)?;
            report.recovered_notes = store.list_notes()?.len();
            report.snapshot = Some(snapshot);
        } else {
            let original = read_only(&root.join("notes.sqlite3"))?;
            let mut target = Store::open(&database)?;
            let mut notes = original.prepare("SELECT id,metadata FROM notes")?;
            let rows =
                notes.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            for row in rows {
                let (note, data) = match row {
                    Ok(value) => value,
                    Err(e) => {
                        report.issues.push(e.to_string());
                        continue;
                    }
                };
                let metadata: NoteMetadata = match serde_json::from_str(&data) {
                    Ok(value) => value,
                    Err(e) => {
                        report.issues.push(format!("Note {note}: {e}"));
                        continue;
                    }
                };
                let mut pages = vec![];
                let mut seen_pages = HashSet::new();
                let mut seen_objects = HashSet::new();
                let mut headers = original
                    .prepare("SELECT header FROM pages WHERE note_id=?1 ORDER BY position")?;
                let mut header_rows = headers.query([&note])?;
                while let Some(row) = header_rows.next()? {
                    let header: PageHeader = match row
                        .get_ref(0)
                        .map_err(Error::from)
                        .and_then(crate::binary::decode_page_header_ref)
                    {
                        Ok(value) => value,
                        Err(e) => {
                            report.issues.push(format!("Page in {note}: {e}"));
                            continue;
                        }
                    };
                    let mut page = Page {
                        ink_text: vec![],
                        id: header.id,
                        properties: header.properties,
                        objects: Default::default(),
                        order: vec![],
                        groups: vec![],
                        revision: header.revision + 1,
                    };
                    let mut objects =
                        original.prepare("SELECT id,data FROM objects WHERE page_id=?1")?;
                    for row in objects.query_map([header.id.to_string()], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, rusqlite::types::Value>(1)?,
                        ))
                    })? {
                        let (id, data) = match row {
                            Ok(value) => value,
                            Err(e) => {
                                report.issues.push(e.to_string());
                                continue;
                            }
                        };
                        match crate::binary::decode_object_value(data) {
                            Ok(object) => {
                                let object = Arc::new(object);
                                let isolated = Page {
                                    id: page.id,
                                    properties: page.properties.clone(),
                                    ink_text: vec![],
                                    groups: vec![],
                                    revision: page.revision,
                                    order: vec![object.id()],
                                    objects: std::collections::BTreeMap::from([(
                                        object.id(),
                                        object.clone(),
                                    )]),
                                };
                                if let Err(error) = (Document {
                                    version: FORMAT_VERSION,
                                    metadata: metadata.clone(),
                                    pages: vec![isolated],
                                })
                                .validate()
                                {
                                    report.issues.push(format!("Object {id}: {error}"));
                                    continue;
                                }
                                page.order.push(object.id());
                                page.objects.insert(object.id(), object);
                            }
                            Err(e) => report.issues.push(format!("Object {id}: {e}")),
                        }
                    }
                    let mut order = header
                        .order
                        .into_iter()
                        .filter(|id| page.objects.contains_key(id))
                        .collect::<Vec<_>>();
                    // Corrupt headers may repeat an object or omit survivors.
                    let mut ordered = HashSet::with_capacity(page.objects.len());
                    order.retain(|id| ordered.insert(*id));
                    for id in &page.order {
                        if ordered.insert(*id) {
                            order.push(*id);
                        }
                    }
                    page.order = order;
                    // Validate annotations only after all surviving ink has been recovered.
                    // A corrupt neighbor must not discard the user's corrected handwriting text.
                    let mut candidate = Document {
                        version: FORMAT_VERSION,
                        metadata: metadata.clone(),
                        pages: vec![page],
                    };
                    let mut annotations = Vec::new();
                    for annotation in header.ink_text {
                        candidate.pages[0].ink_text = vec![annotation];
                        match candidate.validate() {
                            Ok(()) => annotations.push(candidate.pages[0].ink_text.pop().unwrap()),
                            Err(error) => report.issues.push(format!(
                                "Search annotation on page {} skipped: {error}",
                                candidate.pages[0].id
                            )),
                        }
                    }
                    candidate.pages[0].ink_text = annotations;
                    if !seen_pages.insert(candidate.pages[0].id) {
                        report.issues.push(format!(
                            "Duplicate page {} skipped",
                            candidate.pages[0].id
                        ));
                        continue;
                    }
                    if candidate
                        .pages[0]
                        .order
                        .iter()
                        .any(|id| seen_objects.contains(id))
                    {
                        report.issues.push(format!(
                            "Page {} skipped: duplicate object ID across pages",
                            candidate.pages[0].id
                        ));
                        continue;
                    }
                    if let Err(e) = candidate.validate() {
                        report
                            .issues
                            .push(format!("Page {} skipped: {e}", candidate.pages[0].id));
                    } else {
                        let page = candidate.pages.pop().unwrap();
                        seen_objects.extend(page.order.iter().copied());
                        pages.push(page);
                    }
                }
                if pages.is_empty() {
                    report.issues.push(format!("No readable pages in {note}"));
                    continue;
                }
                let recovered_doc = Document {
                    version: FORMAT_VERSION,
                    metadata,
                    pages,
                };
                if let Err(e) = recovered_doc.validate() {
                    report
                        .issues
                        .push(format!("Note {note} skipped: {e}"));
                    continue;
                }
                target.save(&Delta::full(&recovered_doc))?;
                report.recovered_notes += 1;
            }
            if let Ok(mut stmt) = original.prepare("SELECT data FROM notebooks")
                && let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0))
            {
                for row in rows.flatten() {
                    if let Ok(notebook) = serde_json::from_str::<Notebook>(&row) {
                        let _ = target.save_notebook(&notebook);
                    }
                }
            }
            if let Ok(mut stmt) = original.prepare("SELECT key,data FROM settings")
                && let Ok(rows) =
                    stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            {
                for row in rows.flatten() {
                    let _ = target.save_setting(&row.0, &row.1);
                }
            }
            if report.recovered_notes == 0 {
                return Err(Error::Invalid("No readable notes or healthy snapshot was found. Original files were preserved.".into()));
            }
        }
        let assets = destination.join("assets");
        std::fs::create_dir(&assets)?;
        if let Ok(entries) = std::fs::read_dir(root.join("assets")) {
            for entry in entries.flatten() {
                if entry.file_type()?.is_file() {
                    std::fs::copy(entry.path(), assets.join(entry.file_name()))?;
                }
            }
        }
        std::fs::write(
            destination.join("RECOVERY.json"),
            serde_json::to_vec_pretty(&report)?,
        )?;
        Ok(report)
    })();
    // Failed recoveries remain available for examination; originals never move.
    recovered
}

fn pdf_references(background: &PdfBackground, keep: &mut HashSet<String>) {
    keep.insert(background.asset.clone());
    if let Some(preview) = &background.preview_asset {
        keep.insert(preview.clone());
    }
    if let Some(stem) = background.asset.strip_suffix("-unlocked.pdf") {
        keep.insert(format!("{stem}.pdf"));
    }
}

fn asset_references(document: &Document, keep: &mut HashSet<String>) {
    for page in &document.pages {
        if let Some(background) = &page.properties.pdf {
            pdf_references(background, keep);
        }
        for object in page.objects.values() {
            if let Object::Image(image) = object.as_ref() {
                keep.insert(image.asset.clone());
            }
        }
    }
}
/// Quarantine unreferenced assets after considering notes, undo history and every
/// retained snapshot. Nothing is permanently deleted by this maintenance action.
pub fn quarantine_orphans(root: &Path) -> Result<usize> {
    let mut keep = HashSet::new();
    let mut databases = vec![root.join("notes.sqlite3")];
    databases.extend(snapshots(root)?);
    for path in databases {
        let mut temp_file = None;
        let open_path = if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".sqlite3.gz"))
        {
            let tmp = std::env::temp_dir()
                .join(format!("folio-gc-snap-{}.sqlite3", Id::new_v4()));
            materialize_snapshot(&path, &tmp)?;
            temp_file = Some(tmp.clone());
            tmp
        } else {
            path.clone()
        };
        let scan_result = (|| -> Result<()> {
            let connection = read_only(&open_path)?;
            // A damaged snapshot prevents cleanup rather than guessing its references.
            // Validate note metadata readability without decompressing every ink stroke.
            {
                let mut query = connection.prepare("SELECT metadata FROM notes")?;
                for row in query.query_map([], |r| r.get::<_, String>(0))? {
                    let _: NoteMetadata = serde_json::from_str(&row?)?;
                }
            }
            let store = Store {
                connection,
                path: open_path.clone(),
            };
            if let Some(preferences) = store.setting::<serde_json::Value>("preferences")?
                && let Some(templates) = preferences.get("templates").and_then(|v| v.as_array())
            {
                for template in templates {
                    for key in ["asset", "preview"] {
                        if let Some(name) = template.get(key).and_then(|v| v.as_str()) {
                            keep.insert(name.into());
                        }
                    }
                }
            }
            // Scan page headers directly for PDF backgrounds instead of decoding all strokes.
            {
                let mut pages = store.connection.prepare("SELECT header FROM pages")?;
                let mut rows = pages.query([])?;
                while let Some(row) = rows.next()? {
                    let header = crate::binary::decode_page_header_ref(row.get_ref(0)?)?;
                    if let Some(background) = &header.properties.pdf {
                        pdf_references(background, &mut keep);
                    }
                }
            }
            // Only JSON text rows can encode Image objects; binary FLS1/FLS2 blobs are strokes only.
            for table in ["objects", "drafts"] {
                let exists: bool = store.connection.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                    [table],
                    |r| r.get(0),
                )?;
                if !exists {
                    continue;
                }
                let sql = format!("SELECT data FROM {table} WHERE typeof(data)='text'");
                let mut query = store.connection.prepare(&sql)?;
                for row in query.query_map([], |r| r.get::<_, String>(0))? {
                    let object: Object = serde_json::from_str(&row?)?;
                    if let Object::Image(image) = object {
                        keep.insert(image.asset);
                    }
                }
            }
            let has_history: bool = store.connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='history')",
                [],
                |r| r.get(0),
            )?;
            if !has_history {
                return Ok(());
            }
            // Decode legacy JSON history records and FLC2 blobs flagged with asset references;
            // skip stroke-only FLC1/FLC2 blobs without decompressing ink geometry.
            let mut history = store.connection.prepare("SELECT command FROM history")?;
            let mut rows = history.query([])?;
            while let Some(row) = rows.next()? {
                let value = row.get_ref(0)?;
                let command = match value {
                    rusqlite::types::ValueRef::Text(bytes) => serde_json::from_slice(bytes)?,
                    rusqlite::types::ValueRef::Blob(bytes)
                        if binary::blob_may_have_assets(bytes) =>
                    {
                        binary::decode_command_ref(value)?
                    }
                    rusqlite::types::ValueRef::Blob(_) => continue,
                    _ => continue,
                };
                for change in command.changes {
                    match change {
                        Change::Object { before, after, .. } => {
                            for object in before.into_iter().chain(after) {
                                if let Object::Image(image) = object.as_ref() {
                                    keep.insert(image.asset.clone());
                                }
                            }
                        }
                        Change::Page { before, after, .. } => {
                            for page in before.into_iter().chain(after) {
                                asset_references(
                                    &Document {
                                        version: FORMAT_VERSION,
                                        metadata: Document::new("history").metadata,
                                        pages: vec![page],
                                    },
                                    &mut keep,
                                );
                            }
                        }
                        Change::Properties { before, after, .. } => {
                            for properties in [before, after] {
                                if let Some(pdf) = properties.pdf {
                                    pdf_references(&pdf, &mut keep);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            Ok(())
        })();
        if let Some(tmp) = temp_file {
            let _ = std::fs::remove_file(tmp);
        }
        scan_result?;
    }
    let assets = root.join("assets");
    if !assets.is_dir() {
        return Ok(0);
    }
    let quarantine = root.join("orphaned-assets");
    std::fs::create_dir_all(&quarantine)?;
    let mut count = 0;
    for entry in std::fs::read_dir(assets)? {
        let entry = entry?;
        let name = entry.file_name();
        if entry.file_type()?.is_file() && !keep.contains(&name.to_string_lossy().into_owned()) {
            let target = quarantine.join(format!("{}-{}", Id::new_v4(), name.to_string_lossy()));
            match std::fs::rename(entry.path(), target) {
                Ok(()) => count += 1,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    // Skip files transiently held open (e.g. Windows preview/AV handles).
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(count)
}

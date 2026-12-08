use folio_document::*;
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
};
#[derive(Clone, Copy, Debug)]
pub enum ExportKind {
    Notebook,
    Svg,
    Png,
    Pdf,
    Text,
}
pub enum Job {
    Tracked {
        id: Id,
        job: Box<Job>,
    },
    SaveTemplate {
        document: Document,
        assets: PathBuf,
        name: String,
    },
    TemplatePage {
        note: Id,
        path: PathBuf,
        assets: PathBuf,
    },
    Backup {
        root: PathBuf,
        path: PathBuf,
    },
    Restore {
        path: PathBuf,
        destination: PathBuf,
    },
    ImportNotebook {
        note: Id,
        path: PathBuf,
        assets: PathBuf,
    },
    LibraryPreview {
        note: Id,
        updated: u64,
        cover: Option<Id>,
        database: PathBuf,
    },
    Cleanup {
        root: PathBuf,
    },
    PdfPreview {
        background: PdfBackground,
        assets: PathBuf,
        size: u32,
    },
    Preview {
        pixels_budget: u32,
        note: Id,
        page: Id,
        object: std::sync::Arc<Object>,
        assets: PathBuf,
    },
    Search {
        query: String,
        database: PathBuf,
        generation: u64,
    },
    Load {
        id: Id,
        database: PathBuf,
    },
    Export {
        doc: Document,
        page: Id,
        assets: PathBuf,
        path: PathBuf,
        kind: ExportKind,
    },
    ImportPdf {
        note: Id,
        path: PathBuf,
        assets: PathBuf,
        password: Option<String>,
    },
    ImportImage {
        note: Id,
        page: Id,
        path: PathBuf,
        assets: PathBuf,
        position: Point,
        /// Select the image once inserted, as for pasted images.
        select: bool,
    },
    Equation {
        generation: u64,
        existing: Option<Arc<Object>>,
        note: Id,
        page: Id,
        latex: String,
        rect: Rect,
    },
    RecognizedEquation {
        generation: u64,
        review: crate::recognition::RecognitionReview,
    },
}
pub enum Finished {
    Tracked {
        id: Id,
        result: Box<Finished>,
    },
    TemplateSaved(crate::PageTemplate),
    TemplatePage {
        note: Id,
        page: Page,
    },
    Restored(PathBuf),
    NotebookImported {
        note: Id,
        document: Document,
    },
    LibraryPreview {
        note: Id,
        updated: u64,
        result: Result<Option<(Page, usize)>, String>,
    },
    Cleaned(usize),
    Equation {
        generation: u64,
        note: Id,
        page: Id,
        before: Option<Arc<Object>>,
        after: Object,
    },
    RecognizedEquation {
        generation: u64,
        review: crate::recognition::RecognitionReview,
        result: Result<Equation, String>,
    },
    PdfPreview(String),
    PasswordRequired(Id, PathBuf),
    Preview {
        pixels_budget: u32,
        note: Id,
        page: Id,
        object: std::sync::Arc<Object>,
        bounds: Rect,
        width: u32,
        height: u32,
        bgra: Vec<u8>,
    },
    Search {
        generation: u64,
        results: Vec<folio_search::SearchResult>,
    },
    Loaded(Document, History),
    Exported(PathBuf),
    LoadError {
        id: Id,
        message: String,
    },
    ImportError {
        note: Id,
        message: String,
    },
    Pdf {
        note: Id,
        pages: Vec<Page>,
    },
    Image {
        note: Id,
        page: Id,
        object: Object,
        select: bool,
    },
    Cancelled,
    PreviewError {
        note: Id,
        page: Id,
        object: Arc<Object>,
        message: String,
    },
    PdfPreviewError {
        asset: String,
        message: String,
    },
    SearchError {
        generation: u64,
        message: String,
    },
    EquationError {
        generation: u64,
        message: String,
    },
    Error(String),
}
struct Task {
    job: Job,
    token: Arc<AtomicU64>,
    generation: u64,
}
type JobKey = (Id, Id, u8);
pub struct Workers {
    documents: Mutex<Option<mpsc::SyncSender<Task>>>,
    search: Mutex<Option<mpsc::SyncSender<Task>>>,
    pdf_scroll: Mutex<Option<mpsc::SyncSender<Task>>>,
    handles: Mutex<Vec<thread::JoinHandle<()>>>,
    tx: mpsc::SyncSender<Finished>,
    wakeup: folio_storage::WakeupSignal,
    generations: Mutex<std::collections::HashMap<JobKey, Arc<AtomicU64>>>,
    pub results: mpsc::Receiver<Finished>,
}
struct ReaderCache {
    path: PathBuf,
    #[cfg(unix)]
    identity: (u64, u64),
    store: folio_storage::Store,
}
impl ReaderCache {
    #[cfg(unix)]
    fn file_identity(path: &std::path::Path) -> Option<(u64, u64)> {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
    }

    fn get<'a>(
        slot: &'a mut Option<Self>,
        database: &PathBuf,
    ) -> Result<&'a folio_storage::Store, folio_storage::Error> {
        #[cfg(unix)]
        let current = Self::file_identity(database);
        let reusable = slot.as_ref().is_some_and(|cached| {
            cached.path == *database && {
                #[cfg(unix)]
                {
                    current.is_some_and(|id| id == cached.identity)
                }
                #[cfg(not(unix))]
                {
                    true
                }
            }
        });
        if !reusable {
            *slot = None;
            let store = folio_storage::Store::open_reader(database)?;
            #[cfg(unix)]
            let identity = current
                .or_else(|| Self::file_identity(database))
                .unwrap_or((0, 0));
            *slot = Some(Self {
                path: database.clone(),
                #[cfg(unix)]
                identity,
                store,
            });
        }
        Ok(&slot.as_ref().expect("reader initialized").store)
    }
}
impl Workers {
    pub fn set_wakeup(&self, wakeup: folio_storage::Wakeup) {
        self.wakeup.set(wakeup);
    }
    pub fn new() -> Self {
        let (tx, results) = mpsc::sync_channel(8);
        Self {
            documents: Mutex::new(None),
            search: Mutex::new(None),
            pdf_scroll: Mutex::new(None),
            handles: Mutex::new(Vec::new()),
            tx,
            wakeup: folio_storage::WakeupSignal::default(),
            generations: Mutex::new(std::collections::HashMap::new()),
            results,
        }
    }
    fn lane_sender(
        &self,
        slot: &Mutex<Option<mpsc::SyncSender<Task>>>,
        name: &str,
    ) -> mpsc::SyncSender<Task> {
        let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sender) = guard.as_ref() {
            return sender.clone();
        }
        let sender = self.spawn_lane(name);
        *guard = Some(sender.clone());
        sender
    }
    fn spawn_lane(&self, name: &str) -> mpsc::SyncSender<Task> {
        let (sender, receiver) = mpsc::sync_channel::<Task>(16);
        let tx = self.tx.clone();
        let wakeup = self.wakeup.clone();
        let handle = thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let mut reader: Option<ReaderCache> = None;
                loop {
                    let task = if reader.is_some() {
                        #[cfg(unix)]
                        let next = receiver.recv_timeout(std::time::Duration::from_millis(500));
                        #[cfg(not(unix))]
                        let next = receiver.try_recv().map_err(|err| match err {
                            mpsc::TryRecvError::Empty => mpsc::RecvTimeoutError::Timeout,
                            mpsc::TryRecvError::Disconnected => {
                                mpsc::RecvTimeoutError::Disconnected
                            }
                        });
                        match next {
                            Ok(task) => task,
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                reader = None;
                                continue;
                            }
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    } else {
                        match receiver.recv() {
                            Ok(task) => task,
                            Err(_) => break,
                        }
                    };
                    let cancelled = || task.token.load(Ordering::Acquire) != task.generation;
                    let result = if cancelled() {
                        Finished::Cancelled
                    } else {
                        let load_note = match &task.job {
                            Job::Load { id, .. } => Some(*id),
                            _ => None,
                        };
                        let import_note = match &task.job {
                            Job::ImportPdf { note, .. }
                            | Job::ImportImage { note, .. }
                            | Job::ImportNotebook { note, .. }
                            | Job::TemplatePage { note, .. } => Some(*note),
                            _ => None,
                        };
                        let search_generation = match &task.job {
                            Job::Search { generation, .. } => Some(*generation),
                            _ => None,
                        };
                        let equation_generation = match &task.job {
                            Job::Equation { generation, .. } => Some(*generation),
                            _ => None,
                        };
                        let failure = match &task.job {
                            Job::Preview {
                                note, page, object, ..
                            } => Some((Some((*note, *page, object.clone())), None)),
                            Job::PdfPreview { background, .. } => {
                                Some((None, background.preview_asset.clone()))
                            }
                            _ => None,
                        };
                        let result = process(task.job, &mut reader).unwrap_or_else(|message| {
                            reader = None;
                            match failure {
                                Some((Some((note, page, object)), _)) => Finished::PreviewError {
                                    note,
                                    page,
                                    object,
                                    message,
                                },
                                Some((_, Some(asset))) => {
                                    Finished::PdfPreviewError { asset, message }
                                }
                                _ => match import_note {
                                    Some(note) => Finished::ImportError { note, message },
                                    None => match load_note {
                                        Some(id) => Finished::LoadError { id, message },
                                        None => match equation_generation {
                                            Some(generation) => Finished::EquationError {
                                                generation,
                                                message,
                                            },
                                            None => match search_generation {
                                                Some(generation) => Finished::SearchError {
                                                    generation,
                                                    message,
                                                },
                                                None => Finished::Error(message),
                                            },
                                        },
                                    },
                                },
                            }
                        });
                        if cancelled() {
                            Finished::Cancelled
                        } else {
                            result
                        }
                    };
                    if tx.send(result).is_err() {
                        break;
                    }
                    wakeup.notify();
                }
            })
            .expect("start offline worker");
        self.handles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(handle);
        sender
    }
    pub fn submit(&self, job: Job) -> Result<(), String> {
        let sender = match &job {
            Job::Search { .. } | Job::Load { .. } | Job::LibraryPreview { .. } => {
                self.lane_sender(&self.search, "folio-search")
            }
            Job::PdfPreview { size, .. } if *size <= 960 => {
                self.lane_sender(&self.pdf_scroll, "folio-pdf-scroll")
            }
            _ => self.lane_sender(&self.documents, "folio-documents"),
        };
        let key = match &job {
            Job::Search { .. } => Some((Id::nil(), Id::nil(), 1)),
            _ => None,
        };
        let mut map = self
            .generations
            .lock()
            .map_err(|_| "Worker queue unavailable")?;
        map.retain(|_, token| Arc::strong_count(token) > 1);
        let token = if let Some(key) = key {
            map.entry(key)
                .or_insert_with(|| Arc::new(AtomicU64::new(0)))
                .clone()
        } else {
            Arc::new(AtomicU64::new(0))
        };
        let generation = token.load(Ordering::Acquire) + 1;
        // The worker waits on this shared version, so update before it can start.
        let old = token.swap(generation, Ordering::AcqRel);
        match sender.try_send(Task {
            job,
            token: token.clone(),
            generation,
        }) {
            Ok(()) => Ok(()),
            Err(mpsc::TrySendError::Full(_)) => {
                token.store(old, Ordering::Release);
                Err("Background queue is full; try again after pending work finishes".into())
            }
            Err(_) => Err("Background worker stopped".into()),
        }
    }
}
impl Drop for Workers {
    fn drop(&mut self) {
        if let Ok(map) = self.generations.lock() {
            for token in map.values() {
                token.fetch_add(1, Ordering::AcqRel);
            }
        }
        // Close all job channels first so worker threads exit their receive loops,
        // then join them before releasing the controller's DataDirLock.
        for slot in [&self.documents, &self.search, &self.pdf_scroll] {
            if let Ok(mut guard) = slot.lock() {
                guard.take();
            }
        }
        // Drain results so no worker blocks in `tx.send(...)` during shutdown.
        while self.results.try_recv().is_ok() {}
        if let Ok(mut handles) = self.handles.lock() {
            for handle in handles.drain(..) {
                let _ = handle.join();
            }
        }
    }
}
/// Size of an imported image on the page: at most 500 wide, never enlarged.
pub(crate) fn placed_image_size(width: u32, height: u32) -> Point {
    let scale = (500. / width as f32).min(1.);
    Point::new(width as f32 * scale, height as f32 * scale)
}
fn process(job: Job, reader: &mut Option<ReaderCache>) -> Result<Finished, String> {
    (|| -> Result<Finished, Box<dyn std::error::Error>> {
        Ok(match job {
            Job::Tracked { id, job } => Finished::Tracked {
                id,
                result: Box::new(process(*job, reader).unwrap_or_else(Finished::Error)),
            },
            Job::SaveTemplate {
                document,
                assets,
                name,
            } => {
                let id = Id::new_v4();
                let asset = format!("template-{id}.folio");
                crate::portable::export_notebook(&document, &assets, &assets.join(&asset))?;
                let preview = format!("template-{id}.png");
                let preview =
                    folio_export::png(&document.pages[0], &assets, &assets.join(&preview), 0.25)
                        .ok()
                        .map(|_| preview);
                Finished::TemplateSaved(crate::PageTemplate {
                    id,
                    name,
                    asset,
                    preview,
                })
            }
            Job::TemplatePage { note, path, assets } => {
                let mut document = crate::portable::import_notebook(&path, &assets)?;
                if document.pages.len() != 1 {
                    return Err("A page template must contain one page".into());
                }
                Finished::TemplatePage {
                    note,
                    page: document.pages.remove(0),
                }
            }

            Job::Backup { root, path } => {
                crate::portable::backup(&root, &path)?;
                Finished::Exported(path)
            }
            Job::Restore { path, destination } => {
                crate::portable::restore(&path, &destination)?;
                Finished::Restored(destination)
            }
            Job::ImportNotebook { note, path, assets } => Finished::NotebookImported {
                note,
                document: crate::portable::import_notebook(&path, &assets)?,
            },
            Job::LibraryPreview {
                note,
                updated,
                cover,
                database,
            } => {
                let result = ReaderCache::get(reader, &database)
                    .and_then(|store| store.library_preview(note, cover));
                if result.is_err() {
                    *reader = None;
                }
                Finished::LibraryPreview {
                    note,
                    updated,
                    result: result.map_err(|e| e.to_string()),
                }
            }
            Job::Cleanup { root } => {
                Finished::Cleaned(folio_storage::recovery::quarantine_orphans(&root)?)
            }
            Job::PdfPreview {
                background,
                assets,
                size,
            } => {
                folio_pdf::render_preview_scaled(&background, &assets, size)?;
                Finished::PdfPreview(background.preview_asset.unwrap_or_default())
            }
            Job::Preview {
                pixels_budget,
                note,
                page,
                object,
                assets,
            } => {
                let (bounds, pixmap) =
                    folio_export::raster_object_limited(&object, &assets, pixels_budget)?;
                let width = pixmap.width();
                let height = pixmap.height();
                let mut bgra = pixmap.take();
                // Fixed-point reciprocal table for unpremultiplying (c * 255 + a / 2) / a
                // without integer division per channel.
                const UNPREMUL_RECIP: [u32; 256] = {
                    let mut table = [0u32; 256];
                    let mut a = 1u32;
                    while a < 256 {
                        table[a as usize] = ((255u32 << 16) + a / 2) / a;
                        a += 1;
                    }
                    table
                };
                for p in bgra.as_chunks_mut::<4>().0 {
                    let a = p[3];
                    if a == 0 {
                        p[0] = 0;
                        p[1] = 0;
                        p[2] = 0;
                    } else if a == 255 {
                        p.swap(0, 2);
                    } else {
                        let recip = UNPREMUL_RECIP[a as usize];
                        let r = (((p[0] as u32 * recip + 0x8000) >> 16).min(255)) as u8;
                        let g = (((p[1] as u32 * recip + 0x8000) >> 16).min(255)) as u8;
                        let b = (((p[2] as u32 * recip + 0x8000) >> 16).min(255)) as u8;
                        p[0] = b;
                        p[1] = g;
                        p[2] = r;
                    }
                }
                Finished::Preview {
                    pixels_budget,
                    note,
                    page,
                    object,
                    bounds,
                    width,
                    height,
                    bgra,
                }
            }
            Job::Search {
                query,
                database,
                generation,
            } => {
                let store = ReaderCache::get(reader, &database)?;
                let mut results = folio_search::search(&store.connection, &query)?;
                let mut position = store
                    .connection
                    .prepare_cached("SELECT position FROM pages WHERE id=?1 AND note_id=?2")?;
                for result in &mut results {
                    result.page_number = position
                        .query_row([result.page.to_string(), result.note.to_string()], |row| {
                            row.get::<_, i64>(0)
                        })
                        .ok()
                        .and_then(|index| usize::try_from(index).ok())
                        .map(|index| index + 1);
                }
                Finished::Search {
                    generation,
                    results,
                }
            }
            Job::Load { id, database } => {
                let store = ReaderCache::get(reader, &database)?;
                let (document, history) = store
                    .load_with_history(id)?
                    .ok_or("Note no longer exists")?;
                Finished::Loaded(document, history)
            }
            Job::Export {
                doc,
                page,
                assets,
                path,
                kind,
            } => {
                let p = doc.page(page).ok_or("Page no longer exists")?;
                match kind {
                    ExportKind::Notebook => crate::portable::export_notebook(&doc, &assets, &path)?,
                    ExportKind::Svg => {
                        if let Some(bg) = &p.properties.pdf {
                            folio_pdf::render_preview(bg, &assets)?;
                        }
                        folio_export::svg(p, &assets, &path)?;
                    }
                    ExportKind::Png => {
                        if let Some(bg) = &p.properties.pdf {
                            folio_pdf::render_preview(bg, &assets)?;
                        }
                        folio_export::png(p, &assets, &path, 2.)?;
                    }
                    ExportKind::Pdf => folio_export::pdf(&doc, &assets, &path)?,
                    ExportKind::Text => {
                        folio_export::atomic_write(&path, folio_export::text(&doc).as_bytes())?
                    }
                }
                Finished::Exported(path)
            }
            Job::ImportPdf {
                note,
                path,
                assets,
                password,
            } => match folio_pdf::import_with_password(&path, &assets, password.as_deref()) {
                Ok(pages) => Finished::Pdf { note, pages },
                Err(folio_pdf::Error::PasswordRequired) => Finished::PasswordRequired(note, path),
                Err(e) => return Err(Box::new(e)),
            },
            Job::ImportImage {
                note,
                page,
                path,
                assets,
                position,
                select,
            } => {
                struct ClipboardCleanup(Option<PathBuf>);
                impl Drop for ClipboardCleanup {
                    fn drop(&mut self) {
                        if let Some(path) = self.0.take() {
                            let _ = std::fs::remove_file(path);
                        }
                    }
                }
                let _cleanup = ClipboardCleanup(
                    (assets
                        .parent()
                        .is_some_and(|root| path.parent() == Some(&root.join("jobs")))
                        && path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .is_some_and(|name| name.starts_with("clipboard-")))
                    .then(|| path.clone()),
                );
                let reader = image::ImageReader::open(&path)?.with_guessed_format()?;
                let size = reader.into_dimensions()?;
                if size.0 as u64 * size.1 as u64 > 32_000_000 {
                    return Err("Image exceeds 32 million pixels".into());
                }
                let ext = path
                    .extension()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_lowercase();
                if !["png", "jpg", "jpeg", "webp"].contains(&ext.as_str()) {
                    return Err("Supported images: PNG, JPEG, WebP".into());
                }
                let id = Id::new_v4();
                // Content-addressed asset naming deduplicates repeated image imports/pastes.
                let stem = {
                    use sha2::{Digest, Sha256};
                    use std::io::Read;
                    let mut file = std::fs::File::open(&path)?;
                    let mut hasher = Sha256::new();
                    let mut buf = [0u8; 64 * 1024];
                    loop {
                        let n = file.read(&mut buf)?;
                        if n == 0 {
                            break;
                        }
                        hasher.update(&buf[..n]);
                    }
                    let digest = hasher.finalize();
                    const HEX: &[u8; 16] = b"0123456789abcdef";
                    let mut out = String::with_capacity(36);
                    out.push_str("img-");
                    for &b in &digest[..16] {
                        out.push(HEX[(b >> 4) as usize] as char);
                        out.push(HEX[(b & 0xf) as usize] as char);
                    }
                    out
                };
                let existing = assets.join(format!("{stem}.{ext}"));
                let target = if existing.is_file() {
                    existing
                } else {
                    folio_platform::copy_asset(&path, &assets, &stem, &ext)?
                };
                let placed = placed_image_size(size.0, size.1);
                Finished::Image {
                    note,
                    page,
                    select,
                    object: Object::Image(ImageObject {
                        id,
                        asset: target.file_name().unwrap().to_string_lossy().into_owned(),
                        rect: Rect::new(
                            position.x,
                            position.y,
                            placed.x,
                            placed.y,
                        ),
                        transform: Transform::default(),
                        crop: None,
                    }),
                }
            }
            Job::Equation {
                generation,
                existing,
                note,
                page,
                latex,
                rect,
            } => {
                let source = existing.as_ref().and_then(|o| {
                    if let Object::Equation(e) = o.as_ref() {
                        Some(e)
                    } else {
                        None
                    }
                });
                let mut equation = folio_math::equation(
                    latex,
                    source.map(|e| e.source_strokes.clone()).unwrap_or_default(),
                    rect,
                )?;
                if let Some(source) = source {
                    equation.id = source.id;
                    equation.transform = source.transform;
                }
                Finished::Equation {
                    generation,
                    note,
                    page,
                    before: existing,
                    after: Object::Equation(equation),
                }
            }
            Job::RecognizedEquation { generation, review } => {
                let bounds = review.bounds;
                let rect = Rect::new(
                    bounds.min.x,
                    bounds.min.y,
                    bounds.width().max(80.),
                    bounds.height().max(32.),
                );
                let result = folio_math::equation(review.text.clone(), Vec::new(), rect)
                    .map_err(|error| error.to_string());
                Finished::RecognizedEquation {
                    generation,
                    review,
                    result,
                }
            }
        })
    })()
    .map_err(|e| e.to_string())
}

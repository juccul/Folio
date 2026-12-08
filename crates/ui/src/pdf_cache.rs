//! Multi-tier in-memory PDF page cache with parallel, priority-scheduled,
//! streaming `pdftoppm` workers and instant preemption on scroll jumps.
use crate::paint::{RenderImage, notify_images_ready};
use folio_platform::KillHandle;
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread,
};

/// Fast/scroll tier RAM budget (holds ~40–150 rendered pages for instant scrolling).
const SCROLL_BUDGET_BYTES: usize = 96 * 1024 * 1024;
/// High-resolution sharp tier RAM budget (holds current zoomed/HiDPI pages).
const SHARP_BUDGET_BYTES: usize = 48 * 1024 * 1024;
/// Maximum edge stored in the fast/scroll tier before using the sharp slot.
pub(crate) const SHARP_TIER_THRESHOLD: u32 = 960;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PdfPageKey {
    pub assets: PathBuf,
    pub asset: String,
    pub page: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PdfViewportPlan {
    /// Visible pages ordered closest to viewport center first.
    pub visible: Vec<PdfPageKey>,
    /// Lookahead pages ordered by priority (ahead in scroll direction, then behind).
    pub lookahead: Vec<PdfPageKey>,
    /// Sidebar thumbnail pages currently visible in the Pages panel.
    pub thumbnails: Vec<PdfPageKey>,
    /// Fast/scroll rendering edge (360..=960).
    pub scroll_edge: u32,
    /// Target sharp edge matching screen pixel dimensions (480..=2400).
    pub sharp_edge: u32,
    /// Edge for sidebar thumbnails (typically 384).
    pub thumbnail_edge: u32,
    /// Whether viewport motion has settled enough to run sharp upgrades.
    pub settled: bool,
    /// Whether rapid scrolling should preempt slow sharp renders.
    pub fast_moving: bool,
    /// Preferred batch length for streaming contiguous lookahead pages.
    pub chunk_size: u32,
}

/// Quantize a requested pixel edge into clean resolution buckets so small zoom
/// jitter does not trigger repeated re-renders.
pub(crate) fn quantize_sharp_edge(needed_px: f32) -> u32 {
    let needed = needed_px.ceil().clamp(320., 2400.) as u32;
    for bucket in [480, 720, 960, 1440, 1920, 2400] {
        if needed <= bucket {
            return bucket;
        }
    }
    2400
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Priority {
    VisibleBlank = 0,
    LookaheadBlank = 1,
    VisibleUpgrade = 2,
    VisibleSharp = 3,
    Thumbnail = 4,
    IdlePolish = 5,
}

#[derive(Clone)]
struct CachedImage {
    image: Arc<RenderImage>,
    edge: u32,
    bytes: usize,
}

#[derive(Default)]
struct CachedEntry {
    scroll: Option<CachedImage>,
    sharp: Option<CachedImage>,
    last_used: u64,
}
impl CachedEntry {
    fn best(&self) -> Option<&CachedImage> {
        match (&self.sharp, &self.scroll) {
            (Some(sharp), Some(scroll)) => {
                if sharp.edge >= scroll.edge {
                    Some(sharp)
                } else {
                    Some(scroll)
                }
            }
            (Some(sharp), None) => Some(sharp),
            (None, Some(scroll)) => Some(scroll),
            (None, None) => None,
        }
    }
    fn best_edge(&self) -> u32 {
        self.best().map_or(0, |img| img.edge)
    }
    fn is_empty(&self) -> bool {
        self.scroll.is_none() && self.sharp.is_none()
    }
}

struct ActiveJob {
    id: u64,
    assets: PathBuf,
    asset: String,
    first_page: u32,
    last_page: u32,
    next_page: AtomicU32,
    edge: u32,
    priority: Priority,
    cancelled: Arc<AtomicBool>,
    kill: Mutex<Option<KillHandle>>,
}
impl ActiveJob {
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
    fn next_page(&self) -> u32 {
        self.next_page.load(Ordering::Acquire)
    }
    fn cancel_and_kill(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(kill) = self.kill.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            kill.kill();
        }
    }
    fn covers(&self, key: &PdfPageKey, min_edge: u32) -> bool {
        !self.is_cancelled()
            && self.edge >= min_edge
            && self.assets == key.assets
            && self.asset == key.asset
            && key.page >= self.next_page()
            && key.page <= self.last_page
    }
}

struct BatchSpec {
    assets: PathBuf,
    asset: String,
    first_page: u32,
    last_page: u32,
    edge: u32,
    priority: Priority,
}

struct SharedState {
    cache: HashMap<PdfPageKey, CachedEntry>,
    scroll_bytes: usize,
    sharp_bytes: usize,
    clock: u64,
    plan: PdfViewportPlan,
    in_flight: Vec<Arc<ActiveJob>>,
    failed: HashMap<PdfPageKey, String>,
    next_job_id: u64,
    worker_count: usize,
    shutdown: bool,
}

impl SharedState {
    fn new(worker_count: usize) -> Self {
        Self {
            cache: HashMap::new(),
            scroll_bytes: 0,
            sharp_bytes: 0,
            clock: 0,
            plan: PdfViewportPlan::default(),
            in_flight: Vec::new(),
            failed: HashMap::new(),
            next_job_id: 1,
            worker_count,
            shutdown: false,
        }
    }

    fn has_any(&self, key: &PdfPageKey) -> bool {
        self.cache
            .get(key)
            .is_some_and(|entry| entry.best().is_some())
    }

    fn has_edge(&self, key: &PdfPageKey, min_edge: u32) -> bool {
        self.cache
            .get(key)
            .is_some_and(|entry| entry.best_edge() >= min_edge)
    }

    fn is_covered(&self, key: &PdfPageKey, min_edge: u32) -> bool {
        self.in_flight.iter().any(|job| job.covers(key, min_edge))
    }

    fn is_failed(&self, key: &PdfPageKey) -> bool {
        self.failed.contains_key(key)
    }

    fn insert_image(&mut self, key: PdfPageKey, edge: u32, image: Arc<RenderImage>, bytes: usize) {
        self.clock = self.clock.wrapping_add(1);
        let clock = self.clock;
        self.failed.remove(&key);
        let entry = self.cache.entry(key).or_default();
        entry.last_used = clock;
        if edge <= SHARP_TIER_THRESHOLD {
            let replace = entry.scroll.as_ref().is_none_or(|old| edge >= old.edge);
            if replace {
                if let Some(old) = entry.scroll.replace(CachedImage { image, edge, bytes }) {
                    self.scroll_bytes = self.scroll_bytes.saturating_sub(old.bytes);
                }
                self.scroll_bytes = self.scroll_bytes.saturating_add(bytes);
            }
        } else {
            let replace = entry.sharp.as_ref().is_none_or(|old| edge >= old.edge);
            if replace {
                if let Some(old) = entry.sharp.replace(CachedImage { image, edge, bytes }) {
                    self.sharp_bytes = self.sharp_bytes.saturating_sub(old.bytes);
                }
                self.sharp_bytes = self.sharp_bytes.saturating_add(bytes);
            }
        }
        self.evict_over_budget();
    }

    fn evict_over_budget(&mut self) {
        if self.sharp_bytes <= SHARP_BUDGET_BYTES && self.scroll_bytes <= SCROLL_BUDGET_BYTES {
            return;
        }
        let visible: HashSet<&PdfPageKey> = self.plan.visible.iter().collect();
        let protected: HashSet<&PdfPageKey> = self
            .plan
            .visible
            .iter()
            .chain(self.plan.lookahead.iter())
            .chain(self.plan.thumbnails.iter())
            .collect();

        if self.sharp_bytes > SHARP_BUDGET_BYTES {
            let mut candidates: Vec<(bool, u64, PdfPageKey)> = self
                .cache
                .iter()
                .filter_map(|(k, entry)| {
                    entry
                        .sharp
                        .as_ref()
                        .map(|_| (visible.contains(k), entry.last_used, k.clone()))
                })
                .collect();
            // Evict non-visible sharp entries oldest-first before touching visible ones.
            candidates.sort_unstable_by_key(|(is_vis, used, _)| (*is_vis, *used));
            for (is_vis, _, key) in candidates {
                if self.sharp_bytes <= SHARP_BUDGET_BYTES || is_vis {
                    break;
                }
                if let Some(entry) = self.cache.get_mut(&key)
                    && let Some(old) = entry.sharp.take()
                {
                    self.sharp_bytes = self.sharp_bytes.saturating_sub(old.bytes);
                    if entry.is_empty() {
                        self.cache.remove(&key);
                    }
                }
            }
        }

        if self.scroll_bytes > SCROLL_BUDGET_BYTES {
            let mut candidates: Vec<(u8, u64, PdfPageKey)> = self
                .cache
                .iter()
                .filter_map(|(k, entry)| {
                    entry.scroll.as_ref().map(|_| {
                        let tier = if visible.contains(k) {
                            2
                        } else if protected.contains(k) {
                            1
                        } else {
                            0
                        };
                        (tier, entry.last_used, k.clone())
                    })
                })
                .collect();
            candidates.sort_unstable_by_key(|(tier, used, _)| (*tier, *used));
            for (tier, _, key) in candidates {
                if self.scroll_bytes <= SCROLL_BUDGET_BYTES || tier == 2 {
                    break;
                }
                if let Some(entry) = self.cache.get_mut(&key)
                    && let Some(old) = entry.scroll.take()
                {
                    self.scroll_bytes = self.scroll_bytes.saturating_sub(old.bytes);
                    if entry.is_empty() {
                        self.cache.remove(&key);
                    }
                }
            }
        }
    }

    fn preempt_stale_jobs(&mut self) {
        let wanted: HashSet<&PdfPageKey> = self
            .plan
            .visible
            .iter()
            .chain(self.plan.lookahead.iter())
            .chain(self.plan.thumbnails.iter())
            .collect();

        // 1. Cancel any batch whose remaining pages no longer intersect the
        //    desired viewport/lookahead/thumbnail window, or slow sharp renders
        //    when the user starts fast-scrolling again.
        for job in &self.in_flight {
            if job.is_cancelled() {
                continue;
            }
            if self.plan.fast_moving && job.edge > SHARP_TIER_THRESHOLD {
                job.cancel_and_kill();
                continue;
            }
            let still_relevant = (job.next_page()..=job.last_page).any(|page| {
                wanted.contains(&PdfPageKey {
                    assets: job.assets.clone(),
                    asset: job.asset.clone(),
                    page,
                })
            });
            if !still_relevant {
                job.cancel_and_kill();
            }
        }

        // 2. If a visible page is completely blank and uncovered while all
        //    workers are occupied by lower-priority jobs, preempt the lowest-
        //    priority worker so the blank visible page renders immediately.
        let has_starved_visible = self.plan.visible.iter().any(|key| {
            !self.has_any(key) && !self.is_covered(key, 1) && !self.is_failed(key)
        });
        if has_starved_visible {
            let active_count = self
                .in_flight
                .iter()
                .filter(|job| !job.is_cancelled())
                .count();
            if active_count >= self.worker_count
                && let Some(victim) = self
                    .in_flight
                    .iter()
                    .filter(|job| !job.is_cancelled() && job.priority > Priority::VisibleBlank)
                    .max_by_key(|job| {
                        (job.priority, job.last_page.saturating_sub(job.next_page()))
                    })
            {
                victim.cancel_and_kill();
            }
        }
    }

    fn pick_next_batch(&self) -> Option<BatchSpec> {
        let plan = &self.plan;
        let scroll_edge = plan.scroll_edge.clamp(64, 2400);
        let sharp_edge = plan.sharp_edge.clamp(64, 2400);
        let chunk = plan.chunk_size.clamp(1, 12);

        // Pass 1: Visible pages with NO image at all.
        // Extend strictly forward (never backward) into contiguous needed
        // visible/lookahead pages so the visible page still streams out first
        // while amortizing `pdftoppm` startup across the immediate next pages.
        if let Some(seed) = plan
            .visible
            .iter()
            .find(|k| !self.has_any(k) && !self.is_covered(k, 1) && !self.is_failed(k))
        {
            let mut last = seed.page;
            let limit = seed.page.saturating_add(3);
            let eligible: HashSet<&PdfPageKey> = plan
                .visible
                .iter()
                .chain(plan.lookahead.iter().take(4))
                .collect();
            while last < limit {
                let next = PdfPageKey {
                    assets: seed.assets.clone(),
                    asset: seed.asset.clone(),
                    page: last + 1,
                };
                if eligible.contains(&next)
                    && !self.has_any(&next)
                    && !self.is_covered(&next, 1)
                    && !self.is_failed(&next)
                {
                    last += 1;
                } else {
                    break;
                }
            }
            return Some(BatchSpec {
                assets: seed.assets.clone(),
                asset: seed.asset.clone(),
                first_page: seed.page,
                last_page: last,
                edge: scroll_edge,
                priority: Priority::VisibleBlank,
            });
        }

        // Pass 2: Lookahead pages with NO image at all, grouped into contiguous
        // streaming runs for maximum pages/sec throughput.
        if let Some((seed_idx, seed)) = plan
            .lookahead
            .iter()
            .enumerate()
            .find(|(_, k)| !self.has_any(k) && !self.is_covered(k, 1) && !self.is_failed(k))
        {
            let needed = |page: u32| {
                let candidate = PdfPageKey {
                    assets: seed.assets.clone(),
                    asset: seed.asset.clone(),
                    page,
                };
                plan.lookahead.contains(&candidate)
                    && !self.has_any(&candidate)
                    && !self.is_covered(&candidate, 1)
                    && !self.is_failed(&candidate)
            };
            let descending = plan
                .lookahead
                .get(seed_idx + 1)
                .is_some_and(|next| next.asset == seed.asset && next.page + 1 == seed.page);
            let (mut first, mut last) = (seed.page, seed.page);
            if descending {
                let max_back = chunk.min(4);
                while last - first + 1 < max_back && first > 1 && needed(first - 1) {
                    first -= 1;
                }
            } else {
                while last - first + 1 < chunk && needed(last + 1) {
                    last += 1;
                }
            }
            return Some(BatchSpec {
                assets: seed.assets.clone(),
                asset: seed.asset.clone(),
                first_page: first,
                last_page: last,
                edge: scroll_edge,
                priority: Priority::LookaheadBlank,
            });
        }

        // Pass 3: Visible pages that only have a lower fling-tier image now
        // that scrolling slowed down.
        if let Some(seed) = plan.visible.iter().find(|k| {
            !self.has_edge(k, scroll_edge)
                && !self.is_covered(k, scroll_edge)
                && !self.is_failed(k)
        }) {
            let mut last = seed.page;
            while last < seed.page.saturating_add(3) {
                let next = PdfPageKey {
                    assets: seed.assets.clone(),
                    asset: seed.asset.clone(),
                    page: last + 1,
                };
                if plan.visible.contains(&next)
                    && !self.has_edge(&next, scroll_edge)
                    && !self.is_covered(&next, scroll_edge)
                    && !self.is_failed(&next)
                {
                    last += 1;
                } else {
                    break;
                }
            }
            return Some(BatchSpec {
                assets: seed.assets.clone(),
                asset: seed.asset.clone(),
                first_page: seed.page,
                last_page: last,
                edge: scroll_edge,
                priority: Priority::VisibleUpgrade,
            });
        }

        // Pass 4: Crisp viewport-matched upgrade for settled visible pages.
        if plan.settled
            && sharp_edge > scroll_edge
            && let Some(seed) = plan.visible.iter().find(|k| {
                !self.has_edge(k, sharp_edge)
                    && !self.is_covered(k, sharp_edge)
                    && !self.is_failed(k)
            })
        {
            let mut last = seed.page;
            while last < seed.page.saturating_add(2) {
                let next = PdfPageKey {
                    assets: seed.assets.clone(),
                    asset: seed.asset.clone(),
                    page: last + 1,
                };
                if plan.visible.contains(&next)
                    && !self.has_edge(&next, sharp_edge)
                    && !self.is_covered(&next, sharp_edge)
                    && !self.is_failed(&next)
                {
                    last += 1;
                } else {
                    break;
                }
            }
            return Some(BatchSpec {
                assets: seed.assets.clone(),
                asset: seed.asset.clone(),
                first_page: seed.page,
                last_page: last,
                edge: sharp_edge,
                priority: Priority::VisibleSharp,
            });
        }

        // Pass 5: Missing sidebar thumbnails (rendered compactly without 2400px PNGs).
        if !plan.thumbnails.is_empty() {
            let thumb_edge = plan.thumbnail_edge.clamp(128, 768);
            if let Some(seed) = plan
                .thumbnails
                .iter()
                .find(|k| !self.has_any(k) && !self.is_covered(k, 1) && !self.is_failed(k))
            {
                let mut last = seed.page;
                while last < seed.page.saturating_add(5) {
                    let next = PdfPageKey {
                        assets: seed.assets.clone(),
                        asset: seed.asset.clone(),
                        page: last + 1,
                    };
                    if plan.thumbnails.contains(&next)
                        && !self.has_any(&next)
                        && !self.is_covered(&next, 1)
                        && !self.is_failed(&next)
                    {
                        last += 1;
                    } else {
                        break;
                    }
                }
                return Some(BatchSpec {
                    assets: seed.assets.clone(),
                    asset: seed.asset.clone(),
                    first_page: seed.page,
                    last_page: last,
                    edge: thumb_edge,
                    priority: Priority::Thumbnail,
                });
            }
        }

        // Pass 6: While settled, pre-sharpen immediate neighbors and upgrade
        // nearby fling-tier lookahead pages.
        if plan.settled {
            if sharp_edge > scroll_edge
                && let Some(seed) = plan.lookahead.iter().take(3).find(|k| {
                    !self.has_edge(k, sharp_edge)
                        && !self.is_covered(k, sharp_edge)
                        && !self.is_failed(k)
                })
            {
                let mut last = seed.page;
                let next = PdfPageKey {
                    assets: seed.assets.clone(),
                    asset: seed.asset.clone(),
                    page: last + 1,
                };
                if plan.lookahead.iter().take(3).any(|k| k == &next)
                    && !self.has_edge(&next, sharp_edge)
                    && !self.is_covered(&next, sharp_edge)
                    && !self.is_failed(&next)
                {
                    last += 1;
                }
                return Some(BatchSpec {
                    assets: seed.assets.clone(),
                    asset: seed.asset.clone(),
                    first_page: seed.page,
                    last_page: last,
                    edge: sharp_edge,
                    priority: Priority::IdlePolish,
                });
            }
            if let Some(seed) = plan.lookahead.iter().take(8).find(|k| {
                !self.has_edge(k, scroll_edge)
                    && !self.is_covered(k, scroll_edge)
                    && !self.is_failed(k)
            }) {
                let mut last = seed.page;
                while last < seed.page.saturating_add(5) {
                    let next = PdfPageKey {
                        assets: seed.assets.clone(),
                        asset: seed.asset.clone(),
                        page: last + 1,
                    };
                    if plan.lookahead.iter().take(8).any(|k| k == &next)
                        && !self.has_edge(&next, scroll_edge)
                        && !self.is_covered(&next, scroll_edge)
                        && !self.is_failed(&next)
                    {
                        last += 1;
                    } else {
                        break;
                    }
                }
                return Some(BatchSpec {
                    assets: seed.assets.clone(),
                    asset: seed.asset.clone(),
                    first_page: seed.page,
                    last_page: last,
                    edge: scroll_edge,
                    priority: Priority::IdlePolish,
                });
            }
        }

        None
    }
}

struct Pool {
    state: Arc<(Mutex<SharedState>, Condvar)>,
    handles: Vec<thread::JoinHandle<()>>,
}

impl Pool {
    fn new(worker_count: usize) -> Self {
        let state = Arc::new((Mutex::new(SharedState::new(worker_count)), Condvar::new()));
        let mut handles = Vec::with_capacity(worker_count);
        for index in 0..worker_count {
            let shared = state.clone();
            if let Ok(handle) = thread::Builder::new()
                .name(format!("folio-pdf-render-{index}"))
                .spawn(move || worker_loop(shared))
            {
                handles.push(handle);
            }
        }
        Self { state, handles }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.state;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            state.shutdown = true;
            for job in &state.in_flight {
                job.cancel_and_kill();
            }
            cvar.notify_all();
        }
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

fn worker_loop(shared: Arc<(Mutex<SharedState>, Condvar)>) {
    let (lock, cvar) = &*shared;
    loop {
        let job = {
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if state.shutdown {
                    return;
                }
                if let Some(spec) = state.pick_next_batch() {
                    let id = state.next_job_id;
                    state.next_job_id = state.next_job_id.wrapping_add(1);
                    let active = Arc::new(ActiveJob {
                        id,
                        assets: spec.assets,
                        asset: spec.asset,
                        first_page: spec.first_page,
                        last_page: spec.last_page,
                        next_page: AtomicU32::new(spec.first_page),
                        edge: spec.edge,
                        priority: spec.priority,
                        cancelled: Arc::new(AtomicBool::new(false)),
                        kill: Mutex::new(None),
                    });
                    state.in_flight.push(active.clone());
                    break active;
                }
                state = cvar.wait(state).unwrap_or_else(|e| e.into_inner());
            }
        };

        let cancelled_flag = job.cancelled.clone();
        let cancel_check = || cancelled_flag.load(Ordering::Acquire);
        let mut next_expected = job.first_page;

        let result = folio_pdf::render_pages_rgba(
            &job.assets,
            &job.asset,
            job.first_page,
            job.last_page,
            job.edge,
            &cancel_check,
            |kill_handle| {
                let mut slot = job.kill.lock().unwrap_or_else(|e| e.into_inner());
                if job.is_cancelled() {
                    kill_handle.kill();
                } else {
                    *slot = Some(kill_handle);
                }
            },
            |rendered| {
                let bytes = rendered.rgba.len();
                let Some(image) =
                    RenderImage::from_rgba_owned(rendered.width, rendered.height, rendered.rgba)
                        .map(Arc::new)
                else {
                    return;
                };
                let key = PdfPageKey {
                    assets: job.assets.clone(),
                    asset: job.asset.clone(),
                    page: rendered.page,
                };
                next_expected = rendered.page.saturating_add(1);
                job.next_page.store(next_expected, Ordering::Release);
                {
                    let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if !state.shutdown {
                        state.insert_image(key, job.edge, image, bytes);
                    }
                }
                notify_images_ready();
            },
        );

        {
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            state.in_flight.retain(|j| j.id != job.id);
            if let Err(error) = result
                && !job.is_cancelled()
            {
                let message = error.to_string();
                for page in next_expected..=job.last_page {
                    state.failed.insert(
                        PdfPageKey {
                            assets: job.assets.clone(),
                            asset: job.asset.clone(),
                            page,
                        },
                        message.clone(),
                    );
                }
                notify_images_ready();
            }
            // Wake another worker if removing this in-flight job unlocked
            // follow-up work (e.g. a sharp upgrade after scroll tier finished).
            cvar.notify_all();
        }
    }
}

/// Lazily started PDF page rendering cache owned by [`crate::painting::Painter`].
/// Spawns zero background threads until a PDF page is actually requested.
#[derive(Default)]
pub(crate) struct PdfCache {
    pool: Option<Pool>,
    last_plan: Option<PdfViewportPlan>,
    last_thumbnails: Vec<PdfPageKey>,
    last_thumbnail_edge: u32,
}

impl PdfCache {
    fn pool(&mut self) -> &Pool {
        self.pool.get_or_insert_with(|| {
            let workers = thread::available_parallelism()
                .map_or(2, |n| n.get().saturating_sub(1))
                .clamp(2, 6);
            Pool::new(workers)
        })
    }

    #[cfg(test)]
    pub(crate) fn with_workers(workers: usize) -> Self {
        Self {
            pool: Some(Pool::new(workers.max(1))),
            last_plan: None,
            last_thumbnails: Vec::new(),
            last_thumbnail_edge: 384,
        }
    }

    /// Update the active canvas viewport & lookahead plan. Returns without
    /// locking the worker pool if the plan is identical to the previous frame.
    pub(crate) fn sync_viewport(&mut self, mut plan: PdfViewportPlan) {
        if plan.visible.is_empty() && plan.lookahead.is_empty() && self.last_thumbnails.is_empty() {
            if self.pool.is_some() && self.last_plan.is_some() {
                self.last_plan = None;
                let (lock, cvar) = &*self.pool.as_ref().unwrap().state;
                let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                state.plan = PdfViewportPlan::default();
                state.preempt_stale_jobs();
                cvar.notify_all();
            }
            return;
        }
        plan.thumbnails = self.last_thumbnails.clone();
        plan.thumbnail_edge = self.last_thumbnail_edge.max(128);
        if self.last_plan.as_ref() == Some(&plan) {
            return;
        }
        self.last_plan = Some(plan.clone());
        let pool = self.pool();
        let (lock, cvar) = &*pool.state;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.plan = plan;
        state.preempt_stale_jobs();
        cvar.notify_all();
    }

    /// Update the visible sidebar thumbnails list so unannotated PDF pages in
    /// the Pages sidebar render via the same fast streaming pool.
    pub(crate) fn sync_thumbnails(&mut self, keys: Vec<PdfPageKey>, edge: u32) {
        let edge = edge.clamp(128, 768);
        if self.last_thumbnails == keys && self.last_thumbnail_edge == edge {
            return;
        }
        self.last_thumbnails = keys.clone();
        self.last_thumbnail_edge = edge;
        if keys.is_empty() && self.pool.is_none() {
            return;
        }
        if let Some(plan) = &mut self.last_plan {
            plan.thumbnails = keys.clone();
            plan.thumbnail_edge = edge;
        }
        let pool = self.pool();
        let (lock, cvar) = &*pool.state;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.plan.thumbnails = keys;
        state.plan.thumbnail_edge = edge;
        cvar.notify_all();
    }

    /// Return the highest-resolution cached image currently in memory for `key`.
    pub(crate) fn get(&self, key: &PdfPageKey) -> Option<Arc<RenderImage>> {
        let pool = self.pool.as_ref()?;
        let (lock, _) = &*pool.state;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.clock = state.clock.wrapping_add(1);
        let clock = state.clock;
        let entry = state.cache.get_mut(key)?;
        entry.last_used = clock;
        entry.best().map(|cached| cached.image.clone())
    }

    /// Return any recorded rendering error for `key`.
    pub(crate) fn error_for(&self, key: &PdfPageKey) -> Option<String> {
        let pool = self.pool.as_ref()?;
        let (lock, _) = &*pool.state;
        let state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.failed.get(key).cloned()
    }

    /// Clear recorded rendering errors so failed pages are retried.
    pub(crate) fn retry_failed(&mut self) {
        let Some(pool) = self.pool.as_ref() else {
            return;
        };
        let (lock, cvar) = &*pool.state;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.failed.clear();
        cvar.notify_all();
    }

    /// Release all cached images and cancel in-flight renders (e.g. when
    /// leaving the editor for the library).
    pub(crate) fn clear(&mut self) {
        self.last_plan = None;
        self.last_thumbnails.clear();
        let Some(pool) = self.pool.as_ref() else {
            return;
        };
        let (lock, cvar) = &*pool.state;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.plan = PdfViewportPlan::default();
        for job in &state.in_flight {
            job.cancel_and_kill();
        }
        state.cache.clear();
        state.scroll_bytes = 0;
        state.sharp_bytes = 0;
        state.failed.clear();
        cvar.notify_all();
    }

    #[cfg(test)]
    pub(crate) fn cached_edge(&self, key: &PdfPageKey) -> Option<u32> {
        let pool = self.pool.as_ref()?;
        let (lock, _) = &*pool.state;
        let state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.cache.get(key).and_then(|e| e.best().map(|b| b.edge))
    }

    #[cfg(test)]
    pub(crate) fn stats(&self) -> (usize, usize, usize) {
        let Some(pool) = self.pool.as_ref() else {
            return (0, 0, 0);
        };
        let (lock, _) = &*pool.state;
        let state = lock.lock().unwrap_or_else(|e| e.into_inner());
        (state.cache.len(), state.scroll_bytes, state.sharp_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn write_test_pdf(dir: &std::path::Path, page_count: u32) -> String {
        let mut offsets = Vec::new();
        let mut pdf = Vec::from(&b"%PDF-1.4\n"[..]);
        let push_obj = |pdf: &mut Vec<u8>, offsets: &mut Vec<usize>, id: u32, body: &str| {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{id} 0 obj\n{body}\nendobj\n").as_bytes());
        };
        push_obj(&mut pdf, &mut offsets, 1, "<< /Type /Catalog /Pages 2 0 R >>");
        let kids: String = (0..page_count)
            .map(|i| format!("{} 0 R", 3 + i * 2))
            .collect::<Vec<_>>()
            .join(" ");
        push_obj(
            &mut pdf,
            &mut offsets,
            2,
            &format!("<< /Type /Pages /Kids [{kids}] /Count {page_count} /MediaBox [0 0 300 400] >>"),
        );
        for i in 0..page_count {
            let page_id = 3 + i * 2;
            let content_id = page_id + 1;
            let stream = format!("0 0 1 rg 20 20 {} 80 re f", 40 + (i % 100));
            push_obj(
                &mut pdf,
                &mut offsets,
                page_id,
                &format!(
                    "<< /Type /Page /Parent 2 0 R /Resources << >> /Contents {content_id} 0 R >>"
                ),
            );
            push_obj(
                &mut pdf,
                &mut offsets,
                content_id,
                &format!("<< /Length {} >>\nstream\n{stream}\nendstream", stream.len()),
            );
        }
        let xref = pdf.len();
        pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).as_bytes());
        for off in &offsets {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                offsets.len() + 1
            )
            .as_bytes(),
        );
        let name = "fixture.pdf".to_string();
        std::fs::write(dir.join(&name), pdf).unwrap();
        name
    }

    fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if pred() {
                return true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        pred()
    }

    #[::core::prelude::v1::test]
    fn streams_lookahead_upgrades_when_settled_and_preempts_on_scroll_jump() {
        let dir = std::env::temp_dir().join(format!(
            "folio-pdf-cache-{}",
            folio_document::Id::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let asset = write_test_pdf(&dir, 60);
        let key = |page: u32| PdfPageKey {
            assets: dir.clone(),
            asset: asset.clone(),
            page,
        };

        let mut cache = PdfCache::with_workers(2);
        // 1. Scroll plan on page 1 prefetches lookahead in memory with zero PNG disk writes.
        cache.sync_viewport(PdfViewportPlan {
            visible: vec![key(1)],
            lookahead: (2..=10).map(key).collect(),
            thumbnails: Vec::new(),
            scroll_edge: 480,
            sharp_edge: 1440,
            thumbnail_edge: 384,
            settled: false,
            fast_moving: true,
            chunk_size: 4,
        });
        assert!(
            wait_until(Duration::from_secs(5), || {
                cache.get(&key(1)).is_some() && cache.get(&key(6)).is_some()
            }),
            "visible and lookahead pages should stream into RAM"
        );
        assert_eq!(cache.cached_edge(&key(1)), Some(480));
        // Only the original fixture.pdf exists on disk — zero PNG files written.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

        // 2. Settling upgrades visible page 1 to sharp_edge without dropping scroll cache.
        cache.sync_viewport(PdfViewportPlan {
            visible: vec![key(1)],
            lookahead: (2..=6).map(key).collect(),
            thumbnails: Vec::new(),
            scroll_edge: 480,
            sharp_edge: 1440,
            thumbnail_edge: 384,
            settled: true,
            fast_moving: false,
            chunk_size: 4,
        });
        assert!(
            wait_until(Duration::from_secs(5), || {
                cache.cached_edge(&key(1)) == Some(1440)
            }),
            "settled visible page should upgrade to sharp_edge"
        );
        let (count, scroll_bytes, sharp_bytes) = cache.stats();
        assert!(count >= 6 && scroll_bytes > 0 && sharp_bytes > 0);

        // 3. Sudden jump to page 50 preempts old work and renders page 50 promptly.
        cache.sync_viewport(PdfViewportPlan {
            visible: vec![key(50)],
            lookahead: (51..=58).map(key).collect(),
            thumbnails: Vec::new(),
            scroll_edge: 480,
            sharp_edge: 960,
            thumbnail_edge: 384,
            settled: false,
            fast_moving: true,
            chunk_size: 4,
        });
        assert!(
            wait_until(Duration::from_secs(5), || cache.get(&key(50)).is_some()),
            "jumped target page should render promptly"
        );
        // Earlier page 1 remains warm in RAM for instant return scrolling.
        assert!(cache.get(&key(1)).is_some());

        // 4. Error reporting and retry work cleanly, and clear() frees everything.
        let missing = PdfPageKey {
            assets: dir.clone(),
            asset: "missing.pdf".into(),
            page: 1,
        };
        cache.sync_viewport(PdfViewportPlan {
            visible: vec![missing.clone()],
            lookahead: Vec::new(),
            thumbnails: Vec::new(),
            scroll_edge: 480,
            sharp_edge: 480,
            thumbnail_edge: 384,
            settled: false,
            fast_moving: false,
            chunk_size: 4,
        });
        assert!(wait_until(Duration::from_secs(5), || {
            cache.error_for(&missing).is_some()
        }));
        cache.retry_failed();
        assert!(cache.error_for(&missing).is_none());

        cache.clear();
        assert_eq!(cache.stats(), (0, 0, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[::core::prelude::v1::test]
    #[ignore = "manual large-PDF scrolling benchmark; set FOLIO_BENCH_PDF=/path/to/file.pdf"]
    fn benchmark_large_pdf_fast_scroll() {
        let path = PathBuf::from(
            std::env::var("FOLIO_BENCH_PDF").expect("set FOLIO_BENCH_PDF to a PDF path"),
        );
        let dir = std::env::temp_dir().join(format!(
            "folio-pdf-bench-{}",
            folio_document::Id::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let asset = "book.pdf".to_string();
        std::fs::copy(&path, dir.join(&asset)).unwrap();
        let key = |page: u32| PdfPageKey {
            assets: dir.clone(),
            asset: asset.clone(),
            page,
        };

        // Baseline: legacy single-page PNG to disk + PNG decode on 5 pages (500..=504)
        let t0 = Instant::now();
        for p in 500..=504 {
            let bg = folio_document::PdfBackground {
                asset: asset.clone(),
                page: p,
                preview_asset: Some(format!("legacy-{p}.png")),
            };
            folio_pdf::render_preview_scaled(&bg, &dir, 960).unwrap();
            let img = image::open(dir.join(format!("legacy-{p}.png"))).unwrap();
            let rgba = img.into_rgba8();
            let _ = RenderImage::from_rgba_owned(rgba.width(), rgba.height(), rgba.into_raw());
        }
        let legacy_ms = t0.elapsed().as_secs_f64() * 1000.0;
        println!(
            "LEGACY (pdftoppm PNG+fsync+decode) 5 pages @ 960px: {:.1} ms total ({:.1} ms/page)",
            legacy_ms,
            legacy_ms / 5.0
        );

        // New pipeline: PdfCache streaming + lookahead + preemption
        let mut cache = PdfCache::default();
        // Warm start at page 100
        let t_cold = Instant::now();
        cache.sync_viewport(PdfViewportPlan {
            visible: vec![key(100)],
            lookahead: (101..=124).map(key).collect(),
            thumbnails: Vec::new(),
            scroll_edge: 760,
            sharp_edge: 960,
            thumbnail_edge: 384,
            settled: false,
            fast_moving: false,
            chunk_size: 6,
        });
        assert!(wait_until(Duration::from_secs(5), || cache.get(&key(100)).is_some()));
        let cold_ttff = t_cold.elapsed().as_secs_f64() * 1000.0;
        println!("NEW cold time-to-first-frame (page 100 @ 760px): {:.1} ms", cold_ttff);

        // Simulate continuous fast scroll: 40 pages at 25 pages/sec (40 ms/page)
        let mut instant_hits = 0usize;
        let mut max_wait_ms = 0.0_f64;
        let mut total_wait_ms = 0.0_f64;
        for page in 101..=140 {
            thread::sleep(Duration::from_millis(40));
            let t_step = Instant::now();
            cache.sync_viewport(PdfViewportPlan {
                visible: vec![key(page)],
                lookahead: ((page + 1)..=(page + 24))
                    .chain((page.saturating_sub(4)..page).rev())
                    .map(key)
                    .collect(),
                thumbnails: Vec::new(),
                scroll_edge: 560,
                sharp_edge: 960,
                thumbnail_edge: 384,
                settled: false,
                fast_moving: true,
                chunk_size: 6,
            });
            if cache.get(&key(page)).is_some() {
                instant_hits += 1;
            } else {
                assert!(wait_until(Duration::from_secs(5), || cache.get(&key(page)).is_some()));
                let wait = t_step.elapsed().as_secs_f64() * 1000.0;
                total_wait_ms += wait;
                max_wait_ms = max_wait_ms.max(wait);
            }
        }
        println!(
            "NEW continuous fast scroll (40 pages @ 25 pg/s): {}/40 instant 0ms hits, avg wait={:.1}ms, max wait={:.1}ms",
            instant_hits,
            total_wait_ms / 40.0,
            max_wait_ms
        );

        // Sudden huge jump from page 140 -> page 850 while lookahead is running
        let t_jump = Instant::now();
        cache.sync_viewport(PdfViewportPlan {
            visible: vec![key(850)],
            lookahead: (851..=874).map(key).collect(),
            thumbnails: Vec::new(),
            scroll_edge: 560,
            sharp_edge: 960,
            thumbnail_edge: 384,
            settled: false,
            fast_moving: true,
            chunk_size: 6,
        });
        assert!(wait_until(Duration::from_secs(5), || cache.get(&key(850)).is_some()));
        let jump_ms = t_jump.elapsed().as_secs_f64() * 1000.0;
        println!("NEW preemptive jump 140 -> 850 TTFF: {:.1} ms", jump_ms);

        // Return scroll over previously visited pages 140 down to 110
        let mut back_hits = 0usize;
        for page in (110..=140).rev() {
            if cache.get(&key(page)).is_some() {
                back_hits += 1;
            }
        }
        let (cached_pages, scroll_bytes, sharp_bytes) = cache.stats();
        println!(
            "NEW return scroll hits: {}/31 (0ms), cache={} pages ({:.1} MiB scroll, {:.1} MiB sharp)",
            back_hits,
            cached_pages,
            scroll_bytes as f64 / (1024.0 * 1024.0),
            sharp_bytes as f64 / (1024.0 * 1024.0)
        );
        cache.clear();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

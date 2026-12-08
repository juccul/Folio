//! Viewport geometry and spatial indexing; no GPUI dependency.
use folio_document::*;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    hash::{BuildHasherDefault, Hasher},
};

/// Fast non-cryptographic hasher for internal spatial-grid keys (`u64` cells and
/// random v4 UUIDs). Zero external crate dependency.
#[derive(Default)]
struct FxHasher(u64);
impl FxHasher {
    const K: u64 = 0x517cc1b727220a95;
    #[inline]
    fn add(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(Self::K);
    }
}
impl Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for chunk in chunks.by_ref() {
            self.add(u64::from_ne_bytes(chunk.try_into().unwrap()));
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            let mut tail = 0u64;
            for (i, &b) in rem.iter().enumerate() {
                tail |= (b as u64) << (i * 8);
            }
            self.add(tail);
        }
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add(i as u64);
    }
    #[inline]
    fn write_i32(&mut self, i: i32) {
        self.add(i as u32 as u64);
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add(i);
    }
    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add(i as u64);
    }
}
type FxBuildHasher = BuildHasherDefault<FxHasher>;
type FxHashMap<K, V> = HashMap<K, V, FxBuildHasher>;
type FxHashSet<K> = HashSet<K, FxBuildHasher>;

#[inline]
fn cell_key(x: i32, y: i32) -> u64 {
    ((x as u32 as u64) << 32) | (y as u32 as u64)
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    pub zoom: f32,
    pub pan: Point,
    pub rotation: f32,
}
impl Default for Viewport {
    fn default() -> Self {
        Self {
            zoom: 1.,
            pan: Point::new(56., 36.),
            rotation: 0.,
        }
    }
}
impl Viewport {
    pub fn transform(self) -> Transform {
        let (s, c) = self.rotation.sin_cos();
        Transform {
            a: self.zoom * c,
            b: self.zoom * s,
            c: -self.zoom * s,
            d: self.zoom * c,
            tx: self.pan.x,
            ty: self.pan.y,
        }
    }
    pub fn to_document(self, p: Point) -> Point {
        self.transform().inverse().unwrap_or_default().apply(p)
    }
    pub fn to_screen(self, p: Point) -> Point {
        self.transform().apply(p)
    }
    /// How far the view zooms out and in.
    pub const MIN_ZOOM: f32 = 0.25;
    pub const MAX_ZOOM: f32 = 8.;
    pub fn zoom_at(&mut self, factor: f32, anchor: Point) {
        if !factor.is_finite() || factor <= 0. || !anchor.x.is_finite() || !anchor.y.is_finite() {
            return;
        }
        let original = self.to_document(anchor);
        self.zoom = (self.zoom * factor).clamp(Self::MIN_ZOOM, Self::MAX_ZOOM);
        let screen = self.to_screen(original);
        self.pan.x += anchor.x - screen.x;
        self.pan.y += anchor.y - screen.y;
    }
    pub fn fit(&mut self, page: &PageProperties, width: f32, height: f32) {
        if !page.width.is_finite()
            || !page.height.is_finite()
            || page.width <= 0.
            || page.height <= 0.
            || !width.is_finite()
            || !height.is_finite()
        {
            return;
        }
        self.zoom = ((width - 80.) / page.width)
            .min((height - 64.) / page.height)
            .clamp(Self::MIN_ZOOM, 2.);
        self.pan = Point::new((width - page.width * self.zoom) / 2., 32.);
        self.rotation = 0.;
    }
    pub fn visible(self, width: f32, height: f32) -> Rect {
        let inverse = self.transform().inverse().unwrap_or_default();
        Rect::from_points(
            [
                Point::new(0., 0.),
                Point::new(width, 0.),
                Point::new(width, height),
                Point::new(0., height),
            ]
            .map(|p| inverse.apply(p)),
        )
    }
}
/// A centered, continuous stack of finite pages. Infinite canvases remain
/// independent; mixed documents stack each contiguous run of finite pages.
pub struct PageStack {
    pub pages: Vec<(usize, Rect)>,
    pub width: f32,
    pub height: f32,
}
impl PageStack {
    pub const GAP: f32 = 28.;
    pub fn new(pages: &[Page], active: usize) -> Option<Self> {
        if pages.get(active)?.properties.infinite {
            return None;
        }
        let start = (0..active)
            .rev()
            .find(|&i| pages[i].properties.infinite)
            .map_or(0, |i| i + 1);
        let end = (active + 1..pages.len())
            .find(|&i| pages[i].properties.infinite)
            .unwrap_or(pages.len());
        let width = pages[start..end]
            .iter()
            .map(|p| p.properties.width)
            .fold(0., f32::max);
        let mut y = 0.;
        let frames = (start..end)
            .map(|i| {
                let p = &pages[i].properties;
                let frame = Rect::new((width - p.width) / 2., y, p.width, p.height);
                y += p.height + Self::GAP;
                (i, frame)
            })
            .collect();
        Some(Self {
            pages: frames,
            width,
            height: y - Self::GAP,
        })
    }
    pub fn contains(&self, index: usize) -> bool {
        self.try_frame(index).is_some()
    }
    pub fn try_frame(&self, index: usize) -> Option<Rect> {
        let first = self.pages.first()?.0;
        let offset = index.checked_sub(first)?;
        self.pages.get(offset).map(|(_, rect)| *rect)
    }
    pub fn frame(&self, index: usize) -> Rect {
        self.try_frame(index).expect("page index outside PageStack")
    }
    /// Express the same screen transform in a different page's local coordinates,
    /// returning `None` if either page lies outside this contiguous finite stack.
    pub fn try_viewport(&self, viewport: Viewport, active: usize, target: usize) -> Option<Viewport> {
        let from = self.try_frame(active)?.min;
        let to = self.try_frame(target)?.min;
        Some(Viewport {
            pan: viewport.to_screen(Point::new(to.x - from.x, to.y - from.y)),
            ..viewport
        })
    }
    /// Express the same screen transform in a different page's local coordinates.
    pub fn viewport(&self, viewport: Viewport, active: usize, target: usize) -> Viewport {
        self.try_viewport(viewport, active, target)
            .expect("page index outside PageStack")
    }
    pub fn hit(&self, viewport: Viewport, active: usize, screen: Point) -> Option<usize> {
        let p = viewport.to_document(screen);
        let origin = self.frame(active).min;
        let global = Point::new(p.x + origin.x, p.y + origin.y);
        let index = self.pages.partition_point(|(_, r)| r.max.y < global.y);
        self.pages
            .get(index)
            .filter(|(_, r)| r.contains(global))
            .map(|(i, _)| *i)
    }
    pub fn nearest(&self, viewport: Viewport, active: usize, screen: Point) -> usize {
        let y = viewport.to_document(screen).y + self.frame(active).min.y;
        let next = self.pages.partition_point(|(_, r)| r.max.y < y);
        if next == 0 {
            return self.pages[0].0;
        }
        if next == self.pages.len() {
            return self.pages[next - 1].0;
        }
        let before = self.pages[next - 1];
        let after = self.pages[next];
        if y - before.1.max.y <= (after.1.min.y - y).max(0.) {
            before.0
        } else {
            after.0
        }
    }
    fn is_rotated(rotation: f32) -> bool {
        let wrapped =
            (rotation + std::f32::consts::PI).rem_euclid(std::f32::consts::TAU) - std::f32::consts::PI;
        wrapped.abs() > 0.0001
    }
    pub fn clamp_vertical(&self, viewport: &mut Viewport, active: usize, height: f32) {
        if Self::is_rotated(viewport.rotation) {
            return;
        }
        let offset = self.frame(active).min.y * viewport.zoom;
        let minimum = (height - self.height * viewport.zoom - 36.).min(36.);
        viewport.pan.y = (viewport.pan.y - offset).clamp(minimum, 36.) + offset;
    }
    /// [`Self::clamp_vertical`] for a scroll from `previous` (`pan.y` at the
    /// same zoom): beyond the ends it may only move back toward them.
    pub fn clamp_vertical_from(
        &self,
        viewport: &mut Viewport,
        active: usize,
        height: f32,
        previous: f32,
    ) {
        if Self::is_rotated(viewport.rotation) {
            return;
        }
        let offset = self.frame(active).min.y * viewport.zoom;
        let minimum = (height - self.height * viewport.zoom - 36.).min(36.);
        let previous = previous - offset;
        let low = minimum.min(previous);
        let high = 36_f32.max(previous);
        viewport.pan.y = (viewport.pan.y - offset).clamp(low, high) + offset;
    }
    /// Clamp both vertical and horizontal scrolling to keep the page stack
    /// (and any `content` extending beyond page edges, in stack coordinates)
    /// reachable in the viewport. When `previous` is given, scrolling from a
    /// point left beyond the limit (e.g. by zooming) only moves back toward
    /// the limit instead of snapping.
    pub fn clamp(
        &self,
        viewport: &mut Viewport,
        active: usize,
        width: f32,
        height: f32,
        content: Option<Rect>,
        previous: Option<Point>,
    ) {
        let mut bounds = Rect::new(0., 0., self.width, self.height);
        if let Some(extra) = content {
            bounds = bounds.union(extra);
        }
        let origin = self.frame(active).min;
        if Self::is_rotated(viewport.rotation) {
            let local = Rect {
                min: Point::new(bounds.min.x - origin.x, bounds.min.y - origin.y),
                max: Point::new(bounds.max.x - origin.x, bounds.max.y - origin.y),
            };
            clamp_infinite(local, viewport, width, height, previous);
            return;
        }
        let offset_x = origin.x * viewport.zoom;
        let offset_y = origin.y * viewport.zoom;
        let top = 36. - bounds.min.y * viewport.zoom;
        let minimum = (height - bounds.max.y * viewport.zoom - 36.).min(top);
        let (mut low_y, mut high_y) = (minimum, top);
        if let Some(prev) = previous {
            let prev_y = prev.y - offset_y;
            low_y = low_y.min(prev_y);
            high_y = high_y.max(prev_y);
        }
        viewport.pan.y = (viewport.pan.y - offset_y).clamp(low_y, high_y) + offset_y;

        if width > 0. {
            let margin = 56_f32.min(width * 0.15);
            let a = margin - bounds.min.x * viewport.zoom;
            let b = width - margin - bounds.max.x * viewport.zoom;
            let (mut low_x, mut high_x) = (a.min(b), a.max(b));
            if let Some(prev) = previous {
                let prev_x = prev.x - offset_x;
                low_x = low_x.min(prev_x);
                high_x = high_x.max(prev_x);
            }
            viewport.pan.x = (viewport.pan.x - offset_x).clamp(low_x, high_x) + offset_x;
        }
    }
}

/// Clamp panning on an infinite (or rotated) canvas around `content` so the
/// user always has ample blank space past every edge to keep writing and
/// expanding, while never losing the content off screen.
pub fn clamp_infinite(
    content: Rect,
    viewport: &mut Viewport,
    width: f32,
    height: f32,
    previous: Option<Point>,
) {
    if width <= 0. || height <= 0. {
        return;
    }
    let keep_x = (width * 0.15).clamp(80., 160.).min(width * 0.45);
    let keep_y = (height * 0.15).clamp(80., 160.).min(height * 0.45);
    let t = viewport.transform();
    let screen = Rect::from_points(
        [
            content.min,
            Point::new(content.max.x, content.min.y),
            content.max,
            Point::new(content.min.x, content.max.y),
        ]
        .map(|p| t.apply(p)),
    );
    let mut low_x = viewport.pan.x + (keep_x - screen.max.x);
    let mut high_x = viewport.pan.x + (width - keep_x - screen.min.x);
    let mut low_y = viewport.pan.y + (keep_y - screen.max.y);
    let mut high_y = viewport.pan.y + (height - keep_y - screen.min.y);
    if let Some(prev) = previous {
        low_x = low_x.min(prev.x);
        high_x = high_x.max(prev.x);
        low_y = low_y.min(prev.y);
        high_y = high_y.max(prev.y);
    }
    if low_x.is_finite() && high_x.is_finite() && viewport.pan.x.is_finite() {
        let (lo, hi) = (low_x.min(high_x), low_x.max(high_x));
        viewport.pan.x = viewport.pan.x.clamp(lo, hi);
    }
    if low_y.is_finite() && high_y.is_finite() && viewport.pan.y.is_finite() {
        let (lo, hi) = (low_y.min(high_y), low_y.max(high_y));
        viewport.pan.y = viewport.pan.y.clamp(lo, hi);
    }
}
/// Uniform-grid broad phase indexed by dense `u32` handles. Oversize objects
/// use a separate bucket so malformed or enormous geometry cannot create an
/// unbounded allocation.
#[derive(Default)]
pub struct SpatialIndex {
    cells: FxHashMap<u64, Vec<u32>>,
    cell_references: usize,
    oversize: Vec<u32>,
    entries: Vec<Option<(Id, Rect)>>,
    slots: FxHashMap<Id, u32>,
    free_slots: Vec<u32>,
    sources: FxHashMap<Id, Vec<Id>>,
    hidden: FxHashMap<Id, usize>,
    /// Objects whose bounds were explicitly overridden via `insert()` after
    /// `rebuild()`, so bulk `update()` only checks those rather than scanning
    /// every object on the page.
    custom_bounds: FxHashSet<Id>,
    /// Generation-stamped O(1) slot deduplication buffer for multi-cell queries.
    seen: RefCell<(u32, Vec<u32>)>,
    generation: u64,
}
impl SpatialIndex {
    const CELL: f32 = 128.;
    fn cells(r: Rect) -> (i32, i32, i32, i32) {
        (
            (r.min.x / Self::CELL).floor() as i32,
            (r.min.y / Self::CELL).floor() as i32,
            (r.max.x / Self::CELL).floor() as i32,
            (r.max.y / Self::CELL).floor() as i32,
        )
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn is_hidden(&self, id: &Id) -> bool {
        self.hidden.contains_key(id)
    }
    fn valid(r: Rect) -> bool {
        [r.min.x, r.min.y, r.max.x, r.max.y]
            .iter()
            .all(|v| v.is_finite())
            && r.min.x <= r.max.x
            && r.min.y <= r.max.y
    }
    fn bounded(cells: (i32, i32, i32, i32)) -> bool {
        let (x0, y0, x1, y1) = cells;
        let width = (x1 as i64 - x0 as i64 + 1) as u64;
        let height = (y1 as i64 - y0 as i64 + 1) as u64;
        width.checked_mul(height).is_some_and(|count| count <= 4096)
    }
    fn source_ids(object: &Object) -> &[Id] {
        match object {
            Object::Shape(s) => &s.source_strokes,
            Object::Equation(e) => &e.source_strokes,
            _ => &[],
        }
    }
    pub fn remove(&mut self, id: Id) {
        self.custom_bounds.remove(&id);
        if let Some(slot) = self.slots.remove(&id)
            && let Some((_, r)) = self.entries[slot as usize].take()
        {
            self.free_slots.push(slot);
            self.generation = self.generation.wrapping_add(1);
            let (x0, y0, x1, y1) = Self::cells(r);
            if Self::bounded((x0, y0, x1, y1)) {
                for x in x0..=x1 {
                    for y in y0..=y1 {
                        let key = cell_key(x, y);
                        if let Some(ids) = self.cells.get_mut(&key) {
                            if let Some(pos) = ids.iter().position(|&v| v == slot) {
                                ids.swap_remove(pos);
                                self.cell_references -= 1;
                            }
                            if ids.is_empty() {
                                self.cells.remove(&key);
                            }
                        }
                    }
                }
            } else {
                self.oversize.retain(|v| *v != slot);
            }
        }
    }
    pub fn insert(&mut self, id: Id, r: Rect) {
        self.insert_inner(id, r, true);
    }
    fn insert_inner(&mut self, id: Id, r: Rect, mark_custom: bool) {
        if mark_custom {
            self.custom_bounds.insert(id);
        }
        if let Some(&slot) = self.slots.get(&id)
            && let Some((_, old)) = self.entries[slot as usize]
        {
            if old == r {
                return;
            }
            // Small transforms often leave cell membership unchanged. Update the
            // exact bounds and invalidate culling without removing/readding buckets.
            if Self::valid(r) {
                let cells = Self::cells(old);
                let new_cells = Self::cells(r);
                if cells == new_cells || (!Self::bounded(cells) && !Self::bounded(new_cells)) {
                    self.entries[slot as usize] = Some((id, r));
                    self.generation = self.generation.wrapping_add(1);
                    return;
                }
            }
        }
        self.remove(id);
        if !Self::valid(r) {
            return;
        }
        if mark_custom {
            self.custom_bounds.insert(id);
        }
        self.generation = self.generation.wrapping_add(1);
        let slot = if let Some(slot) = self.free_slots.pop() {
            self.entries[slot as usize] = Some((id, r));
            slot
        } else {
            let slot = u32::try_from(self.entries.len()).expect("spatial index exceeds u32::MAX");
            self.entries.push(Some((id, r)));
            slot
        };
        self.slots.insert(id, slot);
        let (x0, y0, x1, y1) = Self::cells(r);
        if !Self::bounded((x0, y0, x1, y1)) {
            self.oversize.push(slot);
            return;
        }
        for x in x0..=x1 {
            for y in y0..=y1 {
                self.cells.entry(cell_key(x, y)).or_default().push(slot);
                self.cell_references += 1;
            }
        }
    }
    pub fn rebuild(&mut self, page: &Page) {
        self.rebuild_inner(page, true);
    }
    fn rebuild_inner(&mut self, page: &Page, shrink: bool) {
        if shrink {
            self.cells.clear();
        } else {
            // Retain existing cell buckets during bulk edits so delete/undo cycles
            // reuse already-allocated bucket Vecs instead of freeing/reallocating.
            for bucket in self.cells.values_mut() {
                bucket.clear();
            }
        }
        self.cell_references = 0;
        self.oversize.clear();
        self.entries.clear();
        self.slots.clear();
        self.free_slots.clear();
        self.sources.clear();
        self.hidden.clear();
        self.custom_bounds.clear();
        self.generation = self.generation.wrapping_add(1);
        let obj_count = page.objects.len();
        self.entries.reserve(obj_count);
        self.slots.reserve(obj_count);
        for o in page.objects.values() {
            let sources = Self::source_ids(o);
            if !sources.is_empty() {
                self.sources.insert(o.id(), sources.to_vec());
                for id in sources {
                    *self.hidden.entry(*id).or_default() += 1;
                }
            }
            let r = o.bounds();
            if !Self::valid(r) {
                continue;
            }
            let id = o.id();
            let slot = u32::try_from(self.entries.len()).expect("spatial index exceeds u32::MAX");
            self.entries.push(Some((id, r)));
            self.slots.insert(id, slot);
            let (x0, y0, x1, y1) = Self::cells(r);
            if !Self::bounded((x0, y0, x1, y1)) {
                self.oversize.push(slot);
            } else {
                for x in x0..=x1 {
                    for y in y0..=y1 {
                        self.cells.entry(cell_key(x, y)).or_default().push(slot);
                        self.cell_references += 1;
                    }
                }
            }
        }
        if !self.hidden.is_empty() {
            let hidden_ids: Vec<Id> = self.hidden.keys().copied().collect();
            for id in hidden_ids {
                self.remove(id);
            }
        }
        if !shrink {
            self.cells.retain(|_, b| !b.is_empty());
        } else {
            self.entries.shrink_to_fit();
            self.slots.shrink_to_fit();
            self.free_slots.shrink_to_fit();
            self.oversize.shrink_to_fit();
            self.cells.shrink_to_fit();
            for bucket in self.cells.values_mut() {
                bucket.shrink_to_fit();
            }
        }
    }
    /// Touch only changed objects and their derived-object sources.
    pub fn update(&mut self, page: &Page, command: &Command) {
        if command
            .changes
            .iter()
            .any(|c| matches!(c, Change::Page { .. }))
        {
            self.rebuild(page);
            return;
        }
        let changed = command
            .changes
            .iter()
            .filter_map(|c| match c {
                Change::Object { page: p, id, .. } if *p == page.id => Some(*id),
                _ => None,
            })
            .collect::<FxHashSet<_>>();
        if changed.is_empty() {
            return;
        }
        // Bulk edits in dense cells otherwise repeatedly retain the same bucket
        // for every removed/moved object. Rebuild once when a substantial part
        // of the page changes, while retaining incremental work for small edits.
        if changed.len() > 64 && changed.len() > self.slots.len() / 4 {
            // Rendered objects (such as text) can extend beyond their nominal
            // frame. Keep any custom measured bounds that differ from nominal.
            let retained: Vec<(Id, Rect)> = if self.custom_bounds.is_empty() {
                Vec::new()
            } else {
                self.custom_bounds
                    .iter()
                    .filter(|id| !changed.contains(id))
                    .filter_map(|id| {
                        let &slot = self.slots.get(id)?;
                        let (_, bounds) = self.entries[slot as usize]?;
                        page.objects
                            .get(id)
                            .filter(|o| o.bounds() != bounds)
                            .map(|_| (*id, bounds))
                    })
                    .collect()
            };
            self.rebuild_inner(page, false);
            for (id, bounds) in retained {
                if self.slots.contains_key(&id) {
                    self.insert_inner(id, bounds, true);
                }
            }
            return;
        }
        let mut affected = changed.clone();
        // Read the actual document state, so this works identically for execute,
        // undo and redo, including sources shared by multiple derived objects.
        for id in changed {
            if let Some(sources) = self.sources.remove(&id) {
                for source in sources {
                    affected.insert(source);
                    if let Some(count) = self.hidden.get_mut(&source) {
                        *count -= 1;
                        if *count == 0 {
                            self.hidden.remove(&source);
                        }
                    }
                }
            }
            if let Some(object) = page.objects.get(&id) {
                let sources = Self::source_ids(object);
                if !sources.is_empty() {
                    self.sources.insert(id, sources.to_vec());
                    for source in sources {
                        affected.insert(*source);
                        *self.hidden.entry(*source).or_default() += 1;
                    }
                }
            }
        }
        for id in affected {
            if !self.hidden.contains_key(&id)
                && let Some(object) = page.objects.get(&id)
            {
                self.insert_inner(id, object.bounds(), false);
            } else {
                self.remove(id);
            }
        }
    }
    pub fn query(&self, r: Rect) -> HashSet<Id> {
        let mut out = HashSet::new();
        self.query_into(r, &mut out);
        out
    }
    /// Clear and reuse the caller's result storage for repeated broad-phase queries.
    pub fn query_into(&self, r: Rect, out: &mut HashSet<Id>) {
        out.clear();
        if !Self::valid(r) {
            return;
        }
        let (x0, y0, x1, y1) = Self::cells(r);
        if !Self::bounded((x0, y0, x1, y1)) {
            self.query_bounds(r, out);
            return;
        }
        let mut candidates = self.oversize.len();
        let budget = self.slots.len().saturating_mul(2);
        // Decide on the dense-object fallback before inspecting buckets;
        // otherwise a query does most of a grid search before scanning bounds.
        // Sparse indexes cannot exceed the budget even if every cell is
        // visited, so they keep their single-pass grid lookup.
        if self.cell_references.saturating_add(self.oversize.len()) > budget {
            for x in x0..=x1 {
                for y in y0..=y1 {
                    if let Some(slots) = self.cells.get(&cell_key(x, y)) {
                        candidates = candidates.saturating_add(slots.len());
                        if candidates > budget {
                            // For dense multi-cell objects, inspecting each object's
                            // bounds once is cheaper than scanning repeated references.
                            self.query_bounds(r, out);
                            return;
                        }
                    }
                }
            }
        }
        if x0 == x1 && y0 == y1 {
            if let Some(slots) = self.cells.get(&cell_key(x0, y0)) {
                for &slot in slots {
                    if let Some((id, bounds)) = self.entries[slot as usize]
                        && bounds.intersects(r)
                    {
                        out.insert(id);
                    }
                }
            }
        } else {
            let mut seen_guard = self.seen.borrow_mut();
            let (stamp, marks) = &mut *seen_guard;
            *stamp = stamp.wrapping_add(1);
            if *stamp == 0 {
                marks.fill(0);
                *stamp = 1;
            }
            if marks.len() < self.entries.len() {
                marks.resize(self.entries.len(), 0);
            }
            let current_stamp = *stamp;
            for x in x0..=x1 {
                for y in y0..=y1 {
                    if let Some(slots) = self.cells.get(&cell_key(x, y)) {
                        for &slot in slots {
                            let idx = slot as usize;
                            if marks[idx] == current_stamp {
                                continue;
                            }
                            marks[idx] = current_stamp;
                            if let Some((id, bounds)) = self.entries[idx]
                                && bounds.intersects(r)
                            {
                                out.insert(id);
                            }
                        }
                    }
                }
            }
        }
        for &slot in &self.oversize {
            if let Some((id, bounds)) = self.entries[slot as usize]
                && bounds.intersects(r)
            {
                out.insert(id);
            }
        }
    }
    fn query_bounds(&self, r: Rect, out: &mut HashSet<Id>) {
        // Pre-reserve when dense fallback is triggered so large results avoid
        // repeated HashSet reallocations and rehashes.
        if out.capacity() < self.slots.len() {
            let mut hits = 0usize;
            for &(_, bounds) in self.entries.iter().flatten() {
                if bounds.intersects(r) {
                    hits += 1;
                }
            }
            if hits == 0 {
                return;
            }
            out.reserve(hits);
        }
        for &(id, bounds) in self.entries.iter().flatten() {
            if bounds.intersects(r) {
                out.insert(id);
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn zoom_preserves_anchor() {
        let mut v = Viewport::default();
        let p = Point::new(340., 260.);
        let before = v.to_document(p);
        v.zoom_at(2., p);
        assert!(v.to_document(p).distance(before) < 0.001);
    }
    #[test]
    fn rotated_roundtrip() {
        let v = Viewport {
            rotation: 0.7,
            zoom: 2.,
            ..Default::default()
        };
        let p = Point::new(4., 80.);
        assert!(v.to_document(v.to_screen(p)).distance(p) < 0.001);
    }
}
#[cfg(test)]
mod incremental_tests {
    use super::*;
    use std::sync::Arc;
    #[test]
    fn dense_bulk_edits_preserve_measured_bounds_and_match_rebuilds_through_undo() {
        let mut doc = Document::new("Dense edits");
        let page = doc.pages[0].id;
        for _ in 0..256 {
            let object = Arc::new(Object::Image(ImageObject {
                id: Id::new_v4(),
                asset: "fixture.png".into(),
                rect: Rect::new(0., 0., 20., 20.),
                transform: Transform::default(),
                crop: None,
            }));
            doc.pages[0].order.push(object.id());
            doc.pages[0].objects.insert(object.id(), object);
        }
        let unchanged = doc.pages[0].order[1];
        let measured = Rect::new(0., 0., 20., 200.);
        let mut index = SpatialIndex::default();
        index.rebuild(&doc.pages[0]);
        index.insert(unchanged, measured);
        let deletion = Command {
            label: "Delete alternating".into(),
            changes: doc.pages[0]
                .order
                .iter()
                .enumerate()
                .step_by(2)
                .map(|(position, id)| Change::Object {
                    page,
                    id: *id,
                    before: Some(doc.pages[0].objects[id].clone()),
                    after: None,
                    index: position,
                })
                .collect(),
        };
        for forward in [true, false, true, false] {
            deletion.apply(&mut doc, forward);
            index.update(&doc.pages[0], &deletion);
            let mut expected = SpatialIndex::default();
            expected.rebuild(&doc.pages[0]);
            expected.insert(unchanged, measured);
            for bounds in [Rect::new(-1., -1., 40., 40.), Rect::new(0., 150., 20., 20.)] {
                assert_eq!(index.query(bounds), expected.query(bounds));
            }
            assert_eq!(index.cell_references, expected.cell_references);
            doc.validate().unwrap();
        }
    }
    #[test]
    fn update_removes_old_cells_and_matches_a_rebuild() {
        let mut doc = Document::new("test");
        let id = Id::new_v4();
        let page = doc.pages[0].id;
        let object = Arc::new(Object::Image(ImageObject {
            id,
            asset: "test.png".into(),
            rect: Rect::new(0., 0., 100., 100.),
            transform: Transform::default(),
            crop: None,
        }));
        doc.pages[0].order.push(id);
        doc.pages[0].objects.insert(id, object.clone());
        let mut index = SpatialIndex::default();
        index.rebuild(&doc.pages[0]);
        let mut after = object.as_ref().clone();
        after.set_transform(Transform::translate(1000., 1000.));
        let command = Command {
            label: "Move".into(),
            changes: vec![Change::Object {
                page,
                id,
                before: Some(object),
                after: Some(Arc::new(after)),
                index: 0,
            }],
        };
        command.apply(&mut doc, true);
        index.update(&doc.pages[0], &command);
        let mut rebuilt = SpatialIndex::default();
        rebuilt.rebuild(&doc.pages[0]);
        for r in [
            Rect::new(0., 0., 128., 128.),
            Rect::new(900., 900., 300., 300.),
        ] {
            assert_eq!(index.query(r), rebuilt.query(r));
        }
    }
}

#[cfg(test)]
mod robustness_tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn reused_queries_match_brute_force_and_clear_previous_results() {
        let mut index = SpatialIndex::default();
        let objects = (0..200)
            .map(|i| {
                let r = Rect::new(
                    (i % 20) as f32 * 47. - 450.,
                    (i / 20) as f32 * 71. - 300.,
                    300.,
                    230.,
                );
                (Id::new_v4(), r)
            })
            .chain(std::iter::once((
                Id::new_v4(),
                Rect::new(-10000., -10000., 20000., 20000.),
            )))
            .collect::<Vec<_>>();
        for &(id, r) in &objects {
            index.insert(id, r);
        }
        let mut output = HashSet::with_capacity(512);
        let capacity = output.capacity();
        for i in 0..100 {
            let r = Rect::new(i as f32 * 19. - 800., i as f32 * 7. - 500., 250., 310.);
            let expected = objects
                .iter()
                .filter(|(_, b)| b.intersects(r))
                .map(|(id, _)| *id)
                .collect::<HashSet<_>>();
            index.query_into(r, &mut output);
            assert_eq!(output, expected);
        }
        index.query_into(Rect::new(-20000., -20000., 40000., 40000.), &mut output);
        assert_eq!(output.len(), objects.len());
        index.query_into(Rect::new(f32::NAN, 0., 10., 10.), &mut output);
        assert!(output.is_empty());
        assert_eq!(output.capacity(), capacity);
        for &(id, _) in &objects {
            index.remove(id);
        }
        assert_eq!(index.cell_references, 0);
        assert!(
            index
                .query(Rect::new(-20000., -20000., 40000., 40000.))
                .is_empty()
        );
    }

    #[test]
    fn huge_and_invalid_geometry_cannot_overflow_grid_cell_counts() {
        let mut index = SpatialIndex::default();
        let id = Id::new_v4();
        let huge = Rect {
            min: Point::new(-f32::MAX, -f32::MAX),
            max: Point::new(f32::MAX, f32::MAX),
        };
        index.insert(id, huge);
        assert_eq!(index.query(huge), HashSet::from([id]));
        assert_eq!(index.query(Rect::new(0., 0., 1., 1.)), HashSet::from([id]));
        index.remove(id);
        assert!(index.query(huge).is_empty());
        let invalid = Rect::new(f32::NAN, 0., 1., 1.);
        index.insert(id, invalid);
        assert!(index.query(huge).is_empty());
        assert!(index.query(invalid).is_empty());
    }

    #[test]
    fn unchanged_bounds_preserve_cache_generation() {
        let mut index = SpatialIndex::default();
        let id = Id::new_v4();
        let bounds = Rect::new(0., 0., 10., 10.);
        index.insert(id, bounds);
        let generation = index.generation();
        index.insert(id, bounds);
        index.remove(Id::new_v4());
        assert_eq!(index.generation(), generation);
        index.insert(id, Rect::new(200., 0., 10., 10.));
        assert_ne!(index.generation(), generation);
        let generation = index.generation();
        let buckets = index.cells.clone();
        let references = index.cell_references;
        index.insert(id, Rect::new(220., 20., 10., 10.));
        assert_ne!(index.generation(), generation);
        assert_eq!(index.cells, buckets);
        assert_eq!(index.cell_references, references);
        assert!(index.query(Rect::new(200., 0., 10., 10.)).is_empty());
        assert_eq!(
            index.query(Rect::new(220., 20., 10., 10.)),
            HashSet::from([id])
        );
        // Oversize-to-oversize moves also keep membership but update bounds.
        index.insert(id, Rect::new(10000., 10000., 20000., 20000.));
        index.insert(id, Rect::new(-40000., -40000., 20000., 20000.));
        assert_eq!(index.oversize, vec![index.slots[&id]]);
        assert!(index.query(Rect::new(10000., 10000., 10., 10.)).is_empty());
        assert_eq!(
            index.query(Rect::new(-40000., -40000., 10., 10.)),
            HashSet::from([id])
        );
        // Invalid replacements remove the previous membership.
        index.insert(id, Rect::new(f32::NAN, 0., 1., 1.));
        assert!(index.oversize.is_empty());
        assert!(index.slots.is_empty());
        assert_eq!(index.cell_references, 0);
    }

    #[test]
    fn shared_sources_remain_hidden_until_last_derived_object_is_deleted() {
        let mut doc = Document::new("shared sources");
        let source = Id::new_v4();
        let image = Arc::new(Object::Image(ImageObject {
            id: source,
            asset: "fixture.png".into(),
            rect: Rect::new(0., 0., 20., 20.),
            transform: Transform::default(),
            crop: None,
        }));
        let shapes = (0..2)
            .map(|_| {
                Arc::new(Object::Shape(Shape {
                    id: Id::new_v4(),
                    kind: ShapeKind::Line,
                    vertices: vec![Point::new(0., 0.), Point::new(20., 20.)],
                    style: PenStyle::default(),
                    transform: Transform::default(),
                    source_strokes: vec![source],
                }))
            })
            .collect::<Vec<_>>();
        for object in std::iter::once(image).chain(shapes.iter().cloned()) {
            doc.pages[0].order.push(object.id());
            doc.pages[0].objects.insert(object.id(), object);
        }
        let mut index = SpatialIndex::default();
        index.rebuild(&doc.pages[0]);
        let region = Rect::new(-10., -10., 100., 100.);
        for (position, shape) in shapes.iter().enumerate() {
            let command = Command {
                label: "Delete derived".into(),
                changes: vec![Change::Object {
                    page: doc.pages[0].id,
                    id: shape.id(),
                    before: Some(shape.clone()),
                    after: None,
                    index: position + 1,
                }],
            };
            command.apply(&mut doc, true);
            index.update(&doc.pages[0], &command);
            let mut rebuilt = SpatialIndex::default();
            rebuilt.rebuild(&doc.pages[0]);
            assert_eq!(index.query(region), rebuilt.query(region));
            assert_eq!(index.query(region).contains(&source), position == 1);
            assert_eq!(index.is_hidden(&source), position == 0);
            command.apply(&mut doc, false);
            index.update(&doc.pages[0], &command);
            assert!(!index.query(region).contains(&source));
            assert!(index.is_hidden(&source));
            command.apply(&mut doc, true);
            index.update(&doc.pages[0], &command);
        }
    }
}

#[cfg(test)]
mod page_stack_tests {
    use super::*;
    fn pages() -> Vec<Page> {
        [(800., 1100.), (400., 600.), (1000., 500.)]
            .map(|(width, height)| {
                let mut p = Page::new();
                p.properties.width = width;
                p.properties.height = height;
                p
            })
            .into()
    }
    #[test]
    fn binary_page_lookup_matches_linear_lookup_at_edges_gaps_and_rotations() {
        let pages = (0..300)
            .map(|i| {
                let mut page = Page::new();
                page.properties.width = 200. + (i % 7) as f32 * 53.;
                page.properties.height = 100. + (i % 11) as f32 * 29.;
                page
            })
            .collect::<Vec<_>>();
        let stack = PageStack::new(&pages, 0).unwrap();
        for rotation in [0., 0.4] {
            let viewport = Viewport {
                rotation,
                zoom: 1.3,
                ..Default::default()
            };
            for &(_, frame) in &stack.pages {
                for y in [
                    frame.min.y - 15.,
                    frame.min.y,
                    frame.center().y,
                    frame.max.y,
                    frame.max.y + 14.,
                ] {
                    let origin = stack.frame(0).min;
                    let screen = viewport.to_screen(Point::new(frame.center().x - origin.x, y));
                    // Use the same roundtrip as the production path at f32 boundaries.
                    let local = viewport.to_document(screen);
                    let global = Point::new(local.x + origin.x, local.y + origin.y);
                    let hit = stack
                        .pages
                        .iter()
                        .find(|(_, r)| r.contains(global))
                        .map(|(i, _)| *i);
                    assert_eq!(stack.hit(viewport, 0, screen), hit);
                    let distance = |r: &Rect| (r.min.y - global.y).max(global.y - r.max.y).max(0.);
                    let nearest = stack
                        .pages
                        .iter()
                        .min_by(|(_, a), (_, b)| distance(a).total_cmp(&distance(b)))
                        .unwrap()
                        .0;
                    assert_eq!(stack.nearest(viewport, 0, screen), nearest);
                }
            }
        }
    }
    #[test]
    fn different_sizes_center_and_hit_test_without_drawing_in_gaps() {
        let stack = PageStack::new(&pages(), 0).unwrap();
        assert_eq!(stack.frame(0), Rect::new(100., 0., 800., 1100.));
        assert_eq!(stack.frame(1), Rect::new(300., 1128., 400., 600.));
        assert_eq!(stack.height, 2256.);
        let viewport = Viewport::default();
        assert_eq!(
            stack.hit(viewport, 0, viewport.to_screen(Point::new(220., 1148.))),
            Some(1)
        );
        assert_eq!(
            stack.hit(viewport, 0, viewport.to_screen(Point::new(0., 1148.))),
            None
        );
        assert_eq!(
            stack.hit(viewport, 0, viewport.to_screen(Point::new(220., 1114.))),
            None
        );
    }
    #[test]
    fn switching_local_coordinates_preserves_screen_positions_even_when_rotated() {
        let stack = PageStack::new(&pages(), 0).unwrap();
        let viewport = Viewport {
            zoom: 1.7,
            rotation: 0.6,
            pan: Point::new(-270., -700.),
        };
        let local = stack.viewport(viewport, 0, 2);
        let p = Point::new(120., 80.);
        let offset = stack.frame(2).min;
        let origin = stack.frame(0).min;
        let screen = viewport.to_screen(Point::new(
            p.x + offset.x - origin.x,
            p.y + offset.y - origin.y,
        ));
        assert!(screen.distance(local.to_screen(p)) < 0.001);
        assert_eq!(stack.hit(local, 2, screen), Some(2));
        assert!(stack.viewport(local, 2, 0).pan.distance(viewport.pan) < 0.001);
    }
    #[test]
    fn vertical_scroll_limits_use_whole_stack_and_survive_rebasing() {
        let stack = PageStack::new(&pages(), 0).unwrap();
        let mut viewport = Viewport {
            pan: Point::new(80., -99999.),
            ..Default::default()
        };
        stack.clamp_vertical(&mut viewport, 0, 700.);
        assert_eq!(viewport.pan.y, 700. - 2256. - 36.);
        let mut last = stack.viewport(viewport, 0, 2);
        stack.clamp_vertical(&mut last, 2, 700.);
        assert_eq!(stack.viewport(last, 2, 0).pan.y, viewport.pan.y);
        viewport.pan.y = 99999.;
        stack.clamp_vertical(&mut viewport, 0, 700.);
        assert_eq!(viewport.pan.y, 36.);
        viewport.zoom = 0.1;
        viewport.pan.y = -99999.;
        stack.clamp_vertical(&mut viewport, 0, 700.);
        assert_eq!(viewport.pan.y, 36.);
        // A zoom may leave the pages beyond the ends; scrolling from there
        // moves back toward them without a jump, and never further out.
        viewport.pan.y = 300.;
        stack.clamp_vertical_from(&mut viewport, 0, 700., 300.);
        assert_eq!(viewport.pan.y, 300.);
        viewport.pan.y = 250.;
        stack.clamp_vertical_from(&mut viewport, 0, 700., 300.);
        assert_eq!(viewport.pan.y, 250.);
        viewport.pan.y = 400.;
        stack.clamp_vertical_from(&mut viewport, 0, 700., 250.);
        assert_eq!(viewport.pan.y, 250.);
        viewport.pan.y = 99999.;
        stack.clamp_vertical_from(&mut viewport, 0, 700., 36.);
        assert_eq!(viewport.pan.y, 36.);

        // Horizontal clamping in page mode keeps the stack reachable, and
        // expands when content extends outside page bounds.
        let mut hview = Viewport {
            zoom: 1.,
            pan: Point::new(-99999., 36.),
            rotation: 0.,
        };
        stack.clamp(&mut hview, 0, 1200., 700., None, None);
        // Stack width (1000) fits inside 1200 - 2*56, so left edge clamps to 56.
        let left_edge = hview.pan.x - stack.frame(0).min.x;
        assert!((left_edge - 56.).abs() < 0.01);
        // When wider than the viewport (zoomed in), right edge clamps to width - 56.
        let mut zoomed = Viewport {
            zoom: 2.,
            pan: Point::new(-99999., 36.),
            rotation: 0.,
        };
        stack.clamp(&mut zoomed, 0, 1200., 700., None, None);
        let right_edge = zoomed.pan.x + (stack.width - stack.frame(0).min.x) * zoomed.zoom;
        assert!((right_edge - (1200. - 56.)).abs() < 0.01);
        let expanded = Rect::new(-400., 0., 2200., stack.height);
        let mut hview2 = Viewport {
            zoom: 1.,
            pan: Point::new(-99999., 36.),
            rotation: 0.,
        };
        stack.clamp(&mut hview2, 0, 1200., 700., Some(expanded), None);
        assert!(hview2.pan.x < hview.pan.x - 500.);

        // Infinite canvas clamping keeps content reachable while allowing room
        // past every edge, and expands when content grows.
        let mut inf = Viewport {
            zoom: 1.,
            pan: Point::new(-99999., -99999.),
            rotation: 0.,
        };
        let small = Rect::new(0., 0., 200., 200.);
        clamp_infinite(small, &mut inf, 1000., 800., None);
        assert_eq!(inf.pan.x, 150. - 200.);
        assert_eq!(inf.pan.y, 120. - 200.);
        let larger = Rect::new(0., 0., 2000., 1800.);
        let mut inf_big = Viewport {
            zoom: 1.,
            pan: Point::new(-99999., -99999.),
            rotation: 0.,
        };
        clamp_infinite(larger, &mut inf_big, 1000., 800., None);
        assert_eq!(inf_big.pan.x, 150. - 2000.);
        assert_eq!(inf_big.pan.y, 120. - 1800.);
    }
    #[test]
    fn infinite_pages_separate_finite_runs() {
        let mut pages = pages();
        pages[1].properties.infinite = true;
        assert!(PageStack::new(&pages, 1).is_none());
        assert_eq!(PageStack::new(&pages, 0).unwrap().pages.len(), 1);
        let last = PageStack::new(&pages, 2).unwrap();
        assert_eq!(last.pages.len(), 1);
        assert_eq!(last.frame(2), Rect::new(0., 0., 1000., 500.));
        assert!(last.try_viewport(Viewport::default(), 0, 2).is_none());
        assert!(last.try_viewport(Viewport::default(), 2, 2).is_some());
        let mut vp = Viewport::default();
        vp.zoom_at(f32::NAN, Point::new(10., 10.));
        assert_eq!(vp.zoom, 1.);
        vp.zoom_at(2., Point::new(f32::NAN, 10.));
        assert_eq!(vp.zoom, 1.);
    }
}

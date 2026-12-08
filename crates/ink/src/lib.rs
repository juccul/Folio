//! GPUI-independent incremental ink processing. Velocity-adaptive filtering,
//! pressure width, distance interpolation and rounded vector outlines.
use folio_document::*;
use std::{f32::consts::PI, sync::Arc};

pub struct StrokeBuilder {
    id: Id,
    style: PenStyle,
    raw: Vec<StrokePoint>,
    path: Vec<PathPoint>,
    filtered: Option<Point>,
    pressure: f32,
}
impl StrokeBuilder {
    pub fn new(style: PenStyle) -> Self {
        Self {
            id: Id::new_v4(),
            style,
            raw: Vec::new(),
            path: Vec::new(),
            filtered: None,
            pressure: 0.5,
        }
    }
    pub fn push(&mut self, p: StrokePoint) {
        if !p.valid() {
            return;
        }
        let position = p.position();
        let prev = self.raw.last().copied();
        self.raw.push(p);
        let previous = self.filtered.unwrap_or(position);
        let dt = prev
            .map(|v| p.timestamp.saturating_sub(v.timestamp).max(1) as f32)
            .unwrap_or(8.);
        let velocity = prev
            .map(|v| position.distance(v.position()) / dt)
            .unwrap_or(0.);
        // Less lag at higher velocity, stronger noise suppression while moving slowly.
        let stabilization = self.style.stabilization.clamp(0., 0.9);
        let alpha = (1. - stabilization * 0.9 / (1. + velocity * 1.5)).clamp(0.12, 1.);
        let filtered = previous.lerp(position, alpha);
        if prev.is_none() {
            self.pressure = p.pressure;
        } else {
            self.pressure += (p.pressure - self.pressure) * 0.65;
        }
        let radius = radius(&self.style, self.pressure, p.tilt_x, p.tilt_y);
        if let Some(last) = self.path.last().copied() {
            let distance = last.position.distance(filtered);
            if distance < 0.12 {
                if let Some(last) = self.path.last_mut() {
                    last.radius = radius
                }
                self.filtered = Some(filtered);
                return;
            }
            let steps = (distance / 1.8).ceil().clamp(1., 256.) as usize;
            for i in 1..=steps {
                let t = i as f32 / steps as f32;
                self.path.push(PathPoint {
                    position: last.position.lerp(filtered, t),
                    radius: last.radius + (radius - last.radius) * t,
                });
            }
        } else {
            self.path.push(PathPoint {
                position: filtered,
                radius,
            });
        }
        self.filtered = Some(filtered);
    }
    pub fn id(&self) -> Id {
        self.id
    }
    pub fn snapshot(&self) -> Option<InkStroke> {
        if self.raw.is_empty() {
            return None;
        }
        Some(InkStroke {
            id: self.id,
            raw: Arc::new(RawSamples::from_slice(&self.raw)),
            path: Arc::new(PathSamples::from_slice(&self.path)),
            style: self.style.clone(),
            transform: Transform::default(),
            created_at: now_ms(),
            fragment_path: None,
            refined_path: None,
            refinement_enabled: false,
        })
    }
    pub fn path(&self) -> &[PathPoint] {
        &self.path
    }
    pub fn style(&self) -> &PenStyle {
        &self.style
    }
    pub fn raw(&self) -> &[StrokePoint] {
        &self.raw
    }
    /// The point [`Self::finish`] adds so the stroke ends where the pen is,
    /// when stabilization has left the path behind it. Live drawing shows it
    /// too, so lifting the pen does not change the stroke's end.
    pub fn catch_up(&self) -> Option<PathPoint> {
        let endpoint = self.raw.last()?.position();
        let last = *self.path.last()?;
        (endpoint.distance(last.position) > 0.2).then_some(PathPoint {
            position: endpoint,
            ..last
        })
    }
    /// The path as [`Self::finish`] would commit it now: caught up with the
    /// pen and, for fountain pens and pencils, tapered at both ends. Live
    /// drawing shows this, so lifting the pen leaves the stroke as drawn.
    pub fn finished_path(&self) -> Vec<PathPoint> {
        let mut path = Vec::with_capacity(self.path.len() + 1);
        path.extend_from_slice(&self.path);
        // Catch the endpoint without changing sensor data.
        if let Some(end) = self.catch_up() {
            path.push(end);
        }
        if matches!(self.style.tool, InkTool::Fountain | InkTool::Pencil) && path.len() > 3 {
            let n = path.len();
            let taper = Self::TAPER.min(n / 2);
            for i in 0..taper {
                let factor = 0.35 + 0.65 * i as f32 / taper as f32;
                path[i].radius *= factor;
                path[n - 1 - i].radius *= factor;
            }
        }
        path
    }
    /// Points at each end of a fountain or pencil stroke that taper.
    pub const TAPER: usize = 8;
    pub fn finish(mut self) -> Option<InkStroke> {
        self.raw.last()?;
        self.path = self.finished_path();
        Some(InkStroke {
            id: self.id,
            raw: Arc::new(RawSamples::from_slice(&self.raw)),
            path: Arc::new(PathSamples::from_slice(&self.path)),
            style: self.style,
            transform: Transform::default(),
            created_at: now_ms(),
            fragment_path: None,
            refined_path: None,
            refinement_enabled: false,
        })
    }
}
/// Reconstruct the finished path directly from `raw` and `style` into a
/// reusable buffer `out`, matching `StrokeBuilder::push` + `finished_path`
/// bit-for-bit without copying raw points into an intermediate `Vec`.
pub fn derive_path_into(raw: &RawSamples, style: &PenStyle, out: &mut Vec<PathPoint>) {
    out.clear();
    if raw.is_empty() {
        return;
    }
    let stabilization = style.stabilization.clamp(0., 0.9);
    let gamma = style.pressure_gamma.clamp(0.2, 3.);
    let unit_gamma = (gamma - 1.0).abs() < 1e-6;
    let width_half = style.width.clamp(0.2, 80.) * 0.5;
    let mut cached_p = f32::NAN;
    let mut cached_pow = 0.0_f32;
    let mut prev_raw: Option<StrokePoint> = None;
    let mut filtered: Option<Point> = None;
    let mut pressure = 0.5_f32;
    let mut last_pos = Point::default();
    for p in raw.iter() {
        if !p.valid() {
            continue;
        }
        let position = p.position();
        last_pos = position;
        let previous = filtered.unwrap_or(position);
        let dt = prev_raw
            .map(|v| p.timestamp.saturating_sub(v.timestamp).max(1) as f32)
            .unwrap_or(8.);
        let velocity = prev_raw
            .map(|v| position.distance(v.position()) / dt)
            .unwrap_or(0.);
        let alpha = (1. - stabilization * 0.9 / (1. + velocity * 1.5)).clamp(0.12, 1.);
        let cur = previous.lerp(position, alpha);
        if prev_raw.is_none() {
            pressure = p.pressure;
        } else {
            pressure += (p.pressure - pressure) * 0.65;
        }
        prev_raw = Some(p);
        let cp = pressure.clamp(0., 1.);
        let shaped_p = if unit_gamma {
            cp
        } else if cp == cached_p {
            cached_pow
        } else {
            let v = cp.powf(gamma);
            cached_p = cp;
            cached_pow = v;
            v
        };
        let factor = match style.tool {
            InkTool::Ballpoint => 0.28 + 0.9 * shaped_p,
            InkTool::Fountain => 0.16 + 1.45 * shaped_p,
            InkTool::Pencil => 0.18 + shaped_p + (p.tilt_x.abs() + p.tilt_y.abs()) / 300.,
            InkTool::Marker => 0.8 + 0.2 * shaped_p,
            InkTool::Highlighter => 1.,
        };
        let r = (width_half * factor).max(0.1);
        if let Some(last) = out.last().copied() {
            let distance = last.position.distance(cur);
            if distance < 0.12 {
                if let Some(last) = out.last_mut() {
                    last.radius = r;
                }
                filtered = Some(cur);
                continue;
            }
            let steps = (distance / 1.8).ceil().clamp(1., 256.) as usize;
            for i in 1..=steps {
                let t = i as f32 / steps as f32;
                out.push(PathPoint {
                    position: last.position.lerp(cur, t),
                    radius: last.radius + (r - last.radius) * t,
                });
            }
        } else {
            out.push(PathPoint {
                position: cur,
                radius: r,
            });
        }
        filtered = Some(cur);
    }
    if prev_raw.is_some()
        && let Some(last) = out.last().copied()
        && last_pos.distance(last.position) > 0.2
    {
        out.push(PathPoint {
            position: last_pos,
            ..last
        });
    }
    if matches!(style.tool, InkTool::Fountain | InkTool::Pencil) && out.len() > 3 {
        let n = out.len();
        let taper = StrokeBuilder::TAPER.min(n / 2);
        for i in 0..taper {
            let factor = 0.35 + 0.65 * i as f32 / taper as f32;
            out[i].radius *= factor;
            out[n - 1 - i].radius *= factor;
        }
    }
}

fn radius(style: &PenStyle, pressure: f32, tx: f32, ty: f32) -> f32 {
    let p = pressure.clamp(0., 1.);
    let gamma = style.pressure_gamma.clamp(0.2, 3.);
    let pressure = if (gamma - 1.0).abs() < 1e-6 {
        p
    } else {
        p.powf(gamma)
    };
    let factor = match style.tool {
        InkTool::Ballpoint => 0.28 + 0.9 * pressure,
        InkTool::Fountain => 0.16 + 1.45 * pressure,
        InkTool::Pencil => 0.18 + pressure + (tx.abs() + ty.abs()) / 300.,
        InkTool::Marker => 0.8 + 0.2 * pressure,
        InkTool::Highlighter => 1.,
    };
    (style.width.clamp(0.2, 80.) * 0.5 * factor).max(0.1)
}
pub fn rebuild(stroke: &mut InkStroke) {
    let mut finished = Vec::with_capacity(stroke.raw.len());
    derive_path_into(&stroke.raw, &stroke.style, &mut finished);
    if finished.is_empty() {
        return;
    }
    if let Some(fragment) = &mut stroke.fragment_path {
        // Repeated cuts retain the whole original centerline. A long fragment
        // must not scan that centerline for every point during a width edit.
        let mut nearest = (fragment.len().saturating_mul(finished.len()) >= 16_384)
            .then(|| finished.iter().copied().enumerate().collect::<Vec<_>>());
        if let Some(points) = &mut nearest {
            build_nearest_tree(points, 0);
        }
        let mut prev_hint: Option<usize> = None;
        for point in fragment {
            if let Some(points) = &nearest {
                let hint = prev_hint.map(|h| {
                    let mut best_i = h;
                    let mut best_d2 = point.position.distance_squared(finished[h].position);
                    for cand in [h.saturating_add(1), h.saturating_sub(1)] {
                        if cand < finished.len() {
                            let d2 = point.position.distance_squared(finished[cand].position);
                            if d2 < best_d2 || (d2 == best_d2 && cand < best_i) {
                                best_i = cand;
                                best_d2 = d2;
                            }
                        }
                    }
                    (best_i, finished[best_i], best_d2)
                });
                let (matched_idx, matched_r) =
                    nearest_radius_with_hint(points, point.position, hint);
                prev_hint = Some(matched_idx);
                point.radius = matched_r;
            } else if let Some(nearest) = finished.iter().min_by(|a, b| {
                let da = a.position.distance_squared(point.position);
                let db = b.position.distance_squared(point.position);
                da.total_cmp(&db)
            }) {
                point.radius = nearest.radius;
            }
        }
    }
    stroke.path = Arc::new(PathSamples::from_slice(&finished));
    stroke.refined_path = None;
    stroke.refinement_enabled = false;
}

fn coordinate(p: Point, axis: usize) -> f32 {
    if axis == 0 { p.x } else { p.y }
}

const NEAREST_LEAF: usize = 16;

/// A balanced, implicit 2-D tree with contiguous leaves of up to `NEAREST_LEAF`
/// points. Median partitioning uses one allocation and bounds recursion to
/// log2(samples), including traces that repeatedly retrace.
fn build_nearest_tree(points: &mut [(usize, PathPoint)], axis: usize) {
    if points.len() <= NEAREST_LEAF {
        return;
    }
    let middle = points.len() / 2;
    let (left, _, right) = points.select_nth_unstable_by(middle, |a, b| {
        coordinate(a.1.position, axis)
            .total_cmp(&coordinate(b.1.position, axis))
            .then_with(|| a.0.cmp(&b.0))
    });
    build_nearest_tree(left, 1 - axis);
    build_nearest_tree(right, 1 - axis);
}

#[cfg(test)]
fn nearest_radius(points: &[(usize, PathPoint)], position: Point) -> f32 {
    nearest_radius_with_hint(points, position, None).1
}

fn nearest_radius_with_hint(
    points: &[(usize, PathPoint)],
    position: Point,
    hint: Option<(usize, PathPoint, f32)>,
) -> (usize, f32) {
    fn search(
        points: &[(usize, PathPoint)],
        position: Point,
        axis: usize,
        best: &mut (usize, PathPoint, f32),
    ) {
        if points.len() <= NEAREST_LEAF {
            for &(index, point) in points {
                let dist2 = position.distance_squared(point.position);
                if dist2 < best.2 || (dist2 == best.2 && index < best.0) {
                    *best = (index, point, dist2);
                }
            }
            return;
        }
        let middle = points.len() / 2;
        let (index, point) = points[middle];
        let dist2 = position.distance_squared(point.position);
        // Match min_by's first-input tie handling despite the tree's reordering.
        if dist2 < best.2 || (dist2 == best.2 && index < best.0) {
            *best = (index, point, dist2);
        }
        let delta = coordinate(position, axis) - coordinate(point.position, axis);
        let (left, right) = (&points[..middle], &points[middle + 1..]);
        let (near, far) = if delta <= 0. {
            (left, right)
        } else {
            (right, left)
        };
        search(near, position, 1 - axis, best);
        if delta * delta <= best.2 {
            search(far, position, 1 - axis, best);
        }
    }
    let mut best = hint.unwrap_or_else(|| {
        let (index, first) = points[0];
        (index, first, position.distance_squared(first.position))
    });
    search(points, position, 0, &mut best);
    (best.0, best.1.radius)
}
/// Reusable scratch buffers for zero-allocation batch stroke outlining.
#[derive(Default)]
pub struct OutlineScratch {
    keep: Vec<bool>,
    pending: Vec<(usize, usize)>,
    samples: Vec<PathPoint>,
    run: Vec<PathPoint>,
    left: Vec<Point>,
    contour: Vec<Point>,
}

/// Precomputed `(cos(i * PI / 16), sin(i * PI / 16))` for `i = 1..=16`.
/// Eliminates `atan2`, `cos`, and `sin` calls in rounded stroke caps.
const SEMICIRCLE_STEPS: [(f32, f32); 16] = [
    (0.980785280, 0.195090322),
    (0.923879533, 0.382683432),
    (0.831469612, 0.555570233),
    (0.707106781, 0.707106781),
    (0.555570233, 0.831469612),
    (0.382683432, 0.923879533),
    (0.195090322, 0.980785280),
    (0.000000000, 1.000000000),
    (-0.195090322, 0.980785280),
    (-0.382683432, 0.923879533),
    (-0.555570233, 0.831469612),
    (-0.707106781, 0.707106781),
    (-0.831469612, 0.555570233),
    (-0.923879533, 0.382683432),
    (-0.980785280, 0.195090322),
    (-1.000000000, 0.000000000),
];

/// Same-winding round brush contours, filled once using NonZero. Split at
/// cusps or turns whose curvature is tighter than the brush radius: offset
/// normals would fold there and cut holes through a retraced stroke. Regular
/// portions remain compact outlines, rather than thousands of overlapping disks.
/// Neither raw samples nor processed centerlines are modified by rendering.
pub fn outline(path: &[PathPoint]) -> Vec<Vec<Point>> {
    let mut scratch = OutlineScratch::default();
    let mut contours = Vec::new();
    visit_outline(path, &mut scratch, |contour| {
        contours.push(contour.to_vec());
    });
    contours
}

/// Stream each same-winding round brush contour into `on_contour` while reusing
/// `scratch` buffers across strokes to avoid per-stroke heap allocations.
pub fn visit_outline(
    path: &[PathPoint],
    scratch: &mut OutlineScratch,
    mut on_contour: impl FnMut(&[Point]),
) {
    render_samples_into(path, &mut scratch.keep, &mut scratch.pending, &mut scratch.samples);
    scratch.run.clear();
    let sample_count = scratch.samples.len();
    let mut prev_len = 0.0_f32;
    for i in 0..sample_count {
        let p = scratch.samples[i];
        if let Some(last) = scratch.run.last_mut() {
            let d2 = last.position.distance_squared(p.position);
            if d2 < 1e-10 {
                last.radius = last.radius.max(p.radius);
                continue;
            }
            let outgoing = d2.sqrt();
            if scratch.run.len() >= 2 {
                let a = scratch.run[scratch.run.len() - 2];
                let b = scratch.run[scratch.run.len() - 1];
                let incoming = prev_len;
                let dot = ((b.position.x - a.position.x) * (p.position.x - b.position.x)
                    + (b.position.y - a.position.y) * (p.position.y - b.position.y))
                    / (incoming * outgoing);
                let limit = (incoming.min(outgoing)
                    / a.radius.max(b.radius).max(p.radius).max(0.1)
                    * 0.8)
                    .min(0.9);
                // cos(limit) <= 1 - limit^2/2 + limit^4/24 on [0, 0.9]; fast-reject smooth turns
                // without calling acos(), and fast-accept sharp turns where dot < cos(0.9).
                let l2 = limit * limit;
                let cos_upper = 1.0 - 0.5 * l2 + (l2 * l2) * (1.0 / 24.0);
                let sharp = if dot >= cos_upper {
                    false
                } else if dot < 0.62160996 {
                    true
                } else {
                    dot.clamp(-1., 1.).acos() > limit
                };
                if sharp || (p.radius - b.radius).abs() > outgoing * 0.5 {
                    round_outline_into(&scratch.run, &mut scratch.left, &mut scratch.contour);
                    on_contour(&scratch.contour);
                    scratch.run.clear();
                    scratch.run.push(b);
                }
            }
            prev_len = outgoing;
        }
        scratch.run.push(p);
    }
    if !scratch.run.is_empty() {
        round_outline_into(&scratch.run, &mut scratch.left, &mut scratch.contour);
        on_contour(&scratch.contour);
    }
}

/// Bound rendering error in both centerline and pressure radius. Process short
/// blocks so simplification cannot become quadratic in a long active stroke.
/// The document continues to own every original processed and raw sample.
#[cfg(test)]
fn render_samples(path: &[PathPoint]) -> Vec<PathPoint> {
    let mut keep = Vec::new();
    let mut pending = Vec::new();
    let mut out = Vec::new();
    render_samples_into(path, &mut keep, &mut pending, &mut out);
    out
}

fn render_samples_into(
    path: &[PathPoint],
    keep: &mut Vec<bool>,
    pending: &mut Vec<(usize, usize)>,
    out: &mut Vec<PathPoint>,
) {
    out.clear();
    if path.len() < 3 {
        out.extend_from_slice(path);
        return;
    }
    keep.clear();
    keep.resize(path.len(), false);
    pending.clear();
    let mut begin = 0;
    while begin < path.len() - 1 {
        let end = (begin + 256).min(path.len() - 1);
        keep[begin] = true;
        keep[end] = true;
        pending.push((begin, end));
        while let Some((a, b)) = pending.pop() {
            let start = path[a];
            let end = path[b];
            let dx = end.position.x - start.position.x;
            let dy = end.position.y - start.position.y;
            let length2 = dx * dx + dy * dy;
            let inv_length2 = if length2 < 1e-10 { 0. } else { 1. / length2 };
            let dr_total = end.radius - start.radius;
            let min_se_r = start.radius.min(end.radius);
            let mut worst = 0.0_f32;
            let mut index = a;
            for (i, p) in path.iter().enumerate().take(b).skip(a + 1) {
                let t = if inv_length2 == 0. {
                    0.
                } else {
                    (((p.position.x - start.position.x) * dx
                        + (p.position.y - start.position.y) * dy)
                        * inv_length2)
                        .clamp(0., 1.)
                };
                let tolerance = (p.radius.min(min_se_r) * 0.015).clamp(0.002, 0.03);
                let ex = p.position.x - (start.position.x + dx * t);
                let ey = p.position.y - (start.position.y + dy * t);
                let dist2 = ex * ex + ey * ey;
                let dr = (p.radius - (start.radius + dr_total * t)).abs();
                // Reject without sqrt whenever dist + dr <= worst * tolerance.
                let need = worst * tolerance - dr;
                if need > 0. && dist2 <= need * need {
                    continue;
                }
                let error = dist2.sqrt() + dr;
                let relative = error / tolerance;
                if relative > worst {
                    worst = relative;
                    index = i;
                }
            }
            if worst > 1. {
                keep[index] = true;
                pending.push((a, index));
                pending.push((index, b));
            }
        }
        begin = end;
    }
    for (p, &kept) in path.iter().zip(keep.iter()) {
        if kept {
            out.push(*p);
        }
    }
}

fn push_semicircle_cap(center: Point, radius: f32, bx: f32, by: f32, out: &mut Vec<Point>) {
    for &(c, s) in &SEMICIRCLE_STEPS {
        let vx = bx * c - by * s;
        let vy = by * c + bx * s;
        out.push(Point::new(center.x + vx * radius, center.y + vy * radius));
    }
}

#[inline]
fn unit_direction(from: Point, to: Point) -> (f32, f32) {
    let dx = to.x - from.x;
    let dy = to.y - from.y;
    let d2 = dx * dx + dy * dy;
    let len = if d2.is_finite() && (d2 > 1e-30 || d2 == 0.) {
        d2.sqrt()
    } else {
        dx.hypot(dy)
    };
    if len < 1e-12 {
        (1., 0.)
    } else {
        (dx / len, dy / len)
    }
}

fn round_outline_into(path: &[PathPoint], left: &mut Vec<Point>, right: &mut Vec<Point>) {
    right.clear();
    if path.len() == 1 {
        let center = path[0].position;
        let r = path[0].radius;
        right.reserve(32);
        right.push(Point::new(center.x + r, center.y));
        for &(c, s) in &SEMICIRCLE_STEPS[..15] {
            right.push(Point::new(center.x + r * c, center.y + r * s));
        }
        right.push(Point::new(center.x - r, center.y));
        for &(c, s) in &SEMICIRCLE_STEPS[..15] {
            right.push(Point::new(center.x - r * c, center.y - r * s));
        }
        return;
    }
    left.clear();
    right.reserve(path.len() * 2 + 32);
    left.reserve(path.len());
    let n = path.len();
    let push_pair = |p: PathPoint, a: Point, b: Point, right: &mut Vec<Point>, left: &mut Vec<Point>| {
        let dx = b.x - a.x;
        let dy = b.y - a.y;
        let inv_len = 1.0 / (dx * dx + dy * dy).sqrt().max(1e-5);
        let nx = -dy * inv_len * p.radius;
        let ny = dx * inv_len * p.radius;
        right.push(Point::new(p.position.x - nx, p.position.y - ny));
        left.push(Point::new(p.position.x + nx, p.position.y + ny));
    };
    push_pair(path[0], path[0].position, path[1].position, right, left);
    for w in path.windows(3) {
        push_pair(w[1], w[0].position, w[2].position, right, left);
    }
    push_pair(path[n - 1], path[n - 2].position, path[n - 1].position, right, left);
    let end = path[n - 1];
    let previous = path[n - 2].position;
    let (ux, uy) = unit_direction(previous, end.position);
    push_semicircle_cap(end.position, end.radius, uy, -ux, right);
    right.extend(left.iter().rev().copied());
    let start = path[0];
    let next = path[1].position;
    let (ux, uy) = unit_direction(start.position, next);
    push_semicircle_cap(start.position, start.radius, -uy, ux, right);
    // Shift by a local origin in f64 to avoid catastrophic cancellation far from (0, 0).
    let origin = right[0];
    let ox = origin.x as f64;
    let oy = origin.y as f64;
    let mut area = 0.0_f64;
    for w in right.windows(2) {
        let ax = w[0].x as f64 - ox;
        let ay = w[0].y as f64 - oy;
        let bx = w[1].x as f64 - ox;
        let by = w[1].y as f64 - oy;
        area += ax * by - bx * ay;
    }
    if area < 0. {
        right.reverse();
    }
}
pub fn circle(center: Point, r: f32, n: usize) -> Vec<Point> {
    (0..n)
        .map(|i| {
            let a = 2. * PI * i as f32 / n as f32;
            Point::new(center.x + r * a.cos(), center.y + r * a.sin())
        })
        .collect()
}
#[inline]
pub fn segment_distance_squared(p: Point, a: Point, b: Point) -> f32 {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let d = dx * dx + dy * dy;
    if d < 1e-8 {
        return p.distance_squared(a);
    }
    let t = (((p.x - a.x) * dx + (p.y - a.y) * dy) / d).clamp(0., 1.);
    let qx = a.x + dx * t;
    let qy = a.y + dy * t;
    let ex = p.x - qx;
    let ey = p.y - qy;
    ex * ex + ey * ey
}
#[inline]
pub fn segment_distance(p: Point, a: Point, b: Point) -> f32 {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let d = dx * dx + dy * dy;
    if d < 1e-8 {
        return p.distance(a);
    }
    let t = ((p.x - a.x) * dx + (p.y - a.y) * dy) / d;
    p.distance(a.lerp(b, t.clamp(0., 1.)))
}
fn is_isotropic(t: Transform) -> bool {
    let sx2 = t.a * t.a + t.b * t.b;
    let sy2 = t.c * t.c + t.d * t.d;
    let dot = t.a * t.c + t.b * t.d;
    (sx2 - sy2).abs() <= 1e-4 * sx2.max(sy2).max(1.) && dot.abs() <= 1e-4 * sx2.max(sy2).max(1.)
}

/// Exact directional radius of a local disk `radius` mapped through affine transform `t`
/// along the document-space vector `(dx, dy)`.
fn directional_brush_radius(t: Transform, local_radius: f32, dx: f32, dy: f32) -> f32 {
    let dist = dx.hypot(dy);
    if dist < 1e-8 {
        return local_radius * t.a.hypot(t.b).max(t.c.hypot(t.d));
    }
    let nx = dx / dist;
    let ny = dy / dist;
    local_radius * (t.a * nx + t.b * ny).hypot(t.c * nx + t.d * ny)
}

fn closest_on_segment(p: Point, a: Point, b: Point) -> Point {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let d = dx * dx + dy * dy;
    if d < 1e-8 {
        return a;
    }
    let t = ((p.x - a.x) * dx + (p.y - a.y) * dy) / d;
    a.lerp(b, t.clamp(0., 1.))
}

fn doc_point_hits_segment(
    p: Point,
    a: Point,
    b: Point,
    ra: f32,
    rb: f32,
    r_doc: f32,
    t: Transform,
) -> bool {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let len2 = dx * dx + dy * dy;
    let u = if len2 < 1e-8 {
        0.
    } else {
        (((p.x - a.x) * dx + (p.y - a.y) * dy) / len2).clamp(0., 1.)
    };
    let q = a.lerp(b, u);
    let local_r = ra + (rb - ra) * u;
    let vx = p.x - q.x;
    let vy = p.y - q.y;
    let dist = vx.hypot(vy);
    if dist <= r_doc + directional_brush_radius(t, local_r, vx, vy) {
        return true;
    }
    if ra != rb {
        for (end, er) in [(a, ra), (b, rb)] {
            let ex = p.x - end.x;
            let ey = p.y - end.y;
            if ex.hypot(ey) <= r_doc + directional_brush_radius(t, er, ex, ey) {
                return true;
            }
        }
    }
    false
}

pub fn hit_stroke(stroke: &InkStroke, p_doc: Point, radius: f32) -> bool {
    let Some(inv) = stroke.transform.inverse() else {
        return false;
    };
    let path = stroke.display_path();
    if path.is_empty() {
        return false;
    }
    if is_isotropic(stroke.transform) {
        let p = inv.apply(p_doc);
        let r = radius / stroke.transform.scale().max(0.001);
        if path.len() == 1 {
            return p.distance(path[0].position) <= r + path[0].radius;
        }
        return path.windows(2).any(|v| {
            let reach = r + v[0].radius.max(v[1].radius);
            let a = v[0].position;
            let b = v[1].position;
            p.x >= a.x.min(b.x) - reach
                && p.x <= a.x.max(b.x) + reach
                && p.y >= a.y.min(b.y) - reach
                && p.y <= a.y.max(b.y) + reach
                && hit_tapered_point(p, a, b, v[0].radius, v[1].radius, r)
        });
    }
    let t = stroke.transform;
    let max_scale = t.a.hypot(t.b).max(t.c.hypot(t.d));
    if path.len() == 1 {
        let c = t.apply(path[0].position);
        let dx = p_doc.x - c.x;
        let dy = p_doc.y - c.y;
        return dx.hypot(dy) <= radius + directional_brush_radius(t, path[0].radius, dx, dy);
    }
    path.windows(2).any(|v| {
        let a = t.apply(v[0].position);
        let b = t.apply(v[1].position);
        let reach = radius + v[0].radius.max(v[1].radius) * max_scale;
        p_doc.x >= a.x.min(b.x) - reach
            && p_doc.x <= a.x.max(b.x) + reach
            && p_doc.y >= a.y.min(b.y) - reach
            && p_doc.y <= a.y.max(b.y) + reach
            && doc_point_hits_segment(p_doc, a, b, v[0].radius, v[1].radius, radius, t)
    })
}
/// Minimize distance minus the interpolated brush radius, rather than using
/// the wider endpoint radius for the whole segment. The brush is the convex
/// hull of its endpoint disks, including the disks' rounded caps.
fn hit_tapered_point(p: Point, a: Point, b: Point, ra: f32, rb: f32, r: f32) -> bool {
    if ra == rb {
        let reach = r + ra;
        return segment_distance_squared(p, a, b) <= reach * reach;
    }
    let dx = b.x as f64 - a.x as f64;
    let dy = b.y as f64 - a.y as f64;
    let len2 = dx * dx + dy * dy;
    let length = len2.sqrt();
    let change = rb as f64 - ra as f64;
    if length <= change.abs() {
        // The larger endpoint disk contains every intermediate disk.
        let (center, radius) = if ra >= rb { (a, ra) } else { (b, rb) };
        let reach = r + radius;
        return p.distance_squared(center) <= reach * reach;
    }
    let px = p.x as f64 - a.x as f64;
    let py = p.y as f64 - a.y as f64;
    let inv_len = 1.0 / length;
    let along = (px * dx + py * dy) * inv_len;
    let perpendicular = (px * dy - py * dx).abs() * inv_len;
    let offset = change * perpendicular / (len2 - change * change).sqrt();
    let t = ((along + offset) * inv_len).clamp(0., 1.);
    let ex = px - dx * t;
    let ey = py - dy * t;
    let reach = r as f64 + ra as f64 + change * t;
    ex * ex + ey * ey <= reach * reach
}
pub fn swept_hit(stroke: &InkStroke, a_doc: Point, b_doc: Point, r_doc: f32) -> bool {
    let bounds = stroke.bounds();
    let doc_sweep = Rect::from_points([a_doc, b_doc]).expand(r_doc);
    if !bounds.intersects(doc_sweep) {
        return false;
    }
    let Some(inv) = stroke.transform.inverse() else {
        return false;
    };
    let path = stroke.display_path();
    if path.is_empty() {
        return false;
    }
    if is_isotropic(stroke.transform) {
        let a = inv.apply(a_doc);
        let b = inv.apply(b_doc);
        let r = r_doc / stroke.transform.scale().max(0.001);
        if path.len() == 1 {
            return segment_distance(path[0].position, a, b) <= r + path[0].radius;
        }
        let sweep_bounds = Rect::from_points([a, b]).expand(r);
        return path.windows(2).any(|pair| {
            let c = pair[0].position;
            let d = pair[1].position;
            let radius = pair[0].radius.max(pair[1].radius);
            if sweep_bounds.min.x > c.x.max(d.x) + radius
                || sweep_bounds.max.x < c.x.min(d.x) - radius
                || sweep_bounds.min.y > c.y.max(d.y) + radius
                || sweep_bounds.max.y < c.y.min(d.y) - radius
            {
                return false;
            }
            if pair[0].radius == pair[1].radius {
                let reach = r + radius;
                return segment_pair_distance_squared(a, b, c, d) <= reach * reach;
            }
            let r0 = r + pair[0].radius;
            let r1 = r + pair[1].radius;
            segments_cross(a, b, c, d)
                || segment_distance_squared(c, a, b) <= r0 * r0
                || segment_distance_squared(d, a, b) <= r1 * r1
                || hit_tapered_point(a, c, d, pair[0].radius, pair[1].radius, r)
                || hit_tapered_point(b, c, d, pair[0].radius, pair[1].radius, r)
        });
    }
    let t = stroke.transform;
    let max_scale = t.a.hypot(t.b).max(t.c.hypot(t.d));
    if path.len() == 1 {
        let c = t.apply(path[0].position);
        let q = closest_on_segment(c, a_doc, b_doc);
        let dx = q.x - c.x;
        let dy = q.y - c.y;
        return dx.hypot(dy) <= r_doc + directional_brush_radius(t, path[0].radius, dx, dy);
    }
    path.windows(2).any(|pair| {
        let c = t.apply(pair[0].position);
        let d = t.apply(pair[1].position);
        let max_r = pair[0].radius.max(pair[1].radius) * max_scale;
        if !doc_sweep.intersects(Rect::from_points([c, d]).expand(max_r)) {
            return false;
        }
        if segments_cross(a_doc, b_doc, c, d) {
            return true;
        }
        let qc = closest_on_segment(c, a_doc, b_doc);
        let qd = closest_on_segment(d, a_doc, b_doc);
        (qc.x - c.x).hypot(qc.y - c.y)
            <= r_doc + directional_brush_radius(t, pair[0].radius, qc.x - c.x, qc.y - c.y)
            || (qd.x - d.x).hypot(qd.y - d.y)
                <= r_doc + directional_brush_radius(t, pair[1].radius, qd.x - d.x, qd.y - d.y)
            || doc_point_hits_segment(a_doc, c, d, pair[0].radius, pair[1].radius, r_doc, t)
            || doc_point_hits_segment(b_doc, c, d, pair[0].radius, pair[1].radius, r_doc, t)
    })
}
/// Whether an eraser of radius `r` sweeping from `a` to `b` touches the
/// drawn outline of a shape (not its interior).
pub fn swept_shape_hit(shape: &Shape, a_doc: Point, b_doc: Point, r_doc: f32) -> bool {
    let Some(inv) = shape.transform.inverse() else {
        return false;
    };
    if is_isotropic(shape.transform) {
        let a = inv.apply(a_doc);
        let b = inv.apply(b_doc);
        let reach = r_doc / shape.transform.scale().max(0.001) + shape.style.width / 2.;
        return match shape.vertices.as_slice() {
            [] => false,
            [p] => segment_distance(*p, a, b) <= reach,
            vertices => vertices
                .windows(2)
                .any(|pair| segment_pair_distance(a, b, pair[0], pair[1]) <= reach),
        };
    }
    let t = shape.transform;
    let half_w = shape.style.width * 0.5;
    match shape.vertices.as_slice() {
        [] => false,
        [p] => {
            let c = t.apply(*p);
            let q = closest_on_segment(c, a_doc, b_doc);
            (q.x - c.x).hypot(q.y - c.y)
                <= r_doc + directional_brush_radius(t, half_w, q.x - c.x, q.y - c.y)
        }
        vertices => vertices.windows(2).any(|pair| {
            let c = t.apply(pair[0]);
            let d = t.apply(pair[1]);
            if segments_cross(a_doc, b_doc, c, d) {
                return true;
            }
            let qc = closest_on_segment(c, a_doc, b_doc);
            let qd = closest_on_segment(d, a_doc, b_doc);
            (qc.x - c.x).hypot(qc.y - c.y)
                <= r_doc + directional_brush_radius(t, half_w, qc.x - c.x, qc.y - c.y)
                || (qd.x - d.x).hypot(qd.y - d.y)
                    <= r_doc + directional_brush_radius(t, half_w, qd.x - d.x, qd.y - d.y)
                || doc_point_hits_segment(a_doc, c, d, half_w, half_w, r_doc, t)
                || doc_point_hits_segment(b_doc, c, d, half_w, half_w, r_doc, t)
        }),
    }
}
fn segments_cross(a: Point, b: Point, c: Point, d: Point) -> bool {
    let cross =
        |a: Point, b: Point, p: Point| (b.x - a.x) * (p.y - a.y) - (b.y - a.y) * (p.x - a.x);
    let opposite = |a: f32, b: f32| (a <= 0. && b >= 0.) || (a >= 0. && b <= 0.);
    Rect::from_points([a, b]).intersects(Rect::from_points([c, d]))
        && opposite(cross(a, b, c), cross(a, b, d))
        && opposite(cross(c, d, a), cross(c, d, b))
}
#[inline]
fn segment_pair_distance_squared(a: Point, b: Point, c: Point, d: Point) -> f32 {
    if segments_cross(a, b, c, d) {
        return 0.;
    }
    segment_distance_squared(a, c, d)
        .min(segment_distance_squared(b, c, d))
        .min(segment_distance_squared(c, a, b))
        .min(segment_distance_squared(d, a, b))
}
fn segment_pair_distance(a: Point, b: Point, c: Point, d: Point) -> f32 {
    if segments_cross(a, b, c, d) {
        return 0.;
    }
    segment_pair_distance_squared(a, b, c, d).sqrt()
}
pub fn inside_polygon(p: Point, polygon: &[Point]) -> bool {
    if polygon.len() < 3 {
        return false;
    }
    let mut inside = false;
    let mut j = polygon.len() - 1;
    for i in 0..polygon.len() {
        let a = polygon[i];
        let b = polygon[j];
        if (a.y > p.y) != (b.y > p.y) && p.x < (b.x - a.x) * (p.y - a.y) / (b.y - a.y) + a.x {
            inside = !inside
        }
        j = i;
    }
    inside
}
/// Optional, non-destructive refinement. Two local smoothing passes retain
/// personal letter structure; raw and ordinary paths remain untouched.
pub fn refine(stroke: &mut InkStroke) {
    let mut path = stroke
        .fragment_path
        .clone()
        .unwrap_or_else(|| stroke.path.to_vec());
    for _ in 0..2 {
        // Keep the original previous sample as we overwrite the output in place.
        // The next sample has not been changed yet, matching a separate input buffer.
        let Some(mut previous) = path.first().copied() else {
            break;
        };
        for i in 1..path.len().saturating_sub(1) {
            let current = path[i];
            path[i].position = current
                .position
                .lerp(previous.position.lerp(path[i + 1].position, 0.5), 0.35);
            previous = current;
        }
    }
    stroke.refined_path = Some(path);
    stroke.refinement_enabled = true;
}

#[cfg(test)]
mod tests {
    use super::*;
    fn stroke() -> InkStroke {
        let mut b = StrokeBuilder::new(PenStyle::default());
        for i in 0..10 {
            b.push(StrokePoint::new(Point::new(i as f32 * 10., 0.), 0.7, i * 8))
        }
        b.finish().unwrap()
    }
    #[test]
    fn raw_samples_survive() {
        let s = stroke();
        assert_eq!(s.raw.len(), 10);
        assert!(s.path.len() > s.raw.len());
        assert!(!outline(&s.path.to_vec()).is_empty());
        // Live drawing shows the catch-up to the pen that finishing commits,
        // so lifting the pen leaves the stroke as it was drawn.
        let mut b = StrokeBuilder::new(PenStyle::default());
        for i in 0..10 {
            b.push(StrokePoint::new(Point::new(i as f32 * 10., 0.), 0.7, i * 8))
        }
        let end = b.catch_up().expect("stabilization trails the pen");
        let mut live = b.path().to_vec();
        live.push(end);
        assert_eq!(b.finished_path(), live);
        assert_eq!(b.finish().unwrap().path.to_vec(), live);
        let mut b = StrokeBuilder::new(PenStyle {
            tool: InkTool::Fountain,
            ..PenStyle::default()
        });
        for i in 0..10 {
            b.push(StrokePoint::new(Point::new(i as f32 * 10., 0.), 0.7, i * 8))
        }
        let live = b.finished_path();
        assert!(live[0].radius < live[live.len() / 2].radius);
        assert!(live[live.len() - 1].radius < live[live.len() / 2].radius);
        assert_eq!(b.finish().unwrap().path.to_vec(), live);
    }
    #[test]
    fn pressure_changes_width() {
        let a = radius(&PenStyle::default(), 0.1, 0., 0.);
        let b = radius(&PenStyle::default(), 1., 0., 0.);
        assert!(b > 2. * a);
    }
    #[test]
    fn polygon_selection() {
        let p = [
            Point::new(0., 0.),
            Point::new(10., 0.),
            Point::new(10., 10.),
            Point::new(0., 10.),
        ];
        assert!(inside_polygon(Point::new(4., 6.), &p));
        assert!(!inside_polygon(Point::new(14., 6.), &p));
    }
    #[test]
    fn reject_invalid_sample() {
        let mut b = StrokeBuilder::new(PenStyle::default());
        b.push(StrokePoint::new(Point::new(f32::NAN, 0.), 0.5, 0));
        assert!(b.finish().is_none());
    }
    #[test]
    fn in_place_refinement_matches_simultaneous_neighbor_updates() {
        let mut s = stroke();
        let before = s.clone();
        for count in [None, Some(0), Some(1), Some(2), Some(3), Some(4096)] {
            s.fragment_path = count.map(|count| {
                (0..count)
                    .map(|i| PathPoint {
                        position: Point::new(i as f32, (i as f32 * 0.17).sin() * 8.),
                        radius: 1. + i as f32 * 0.001,
                    })
                    .collect()
            });
            let mut expected = s
            .fragment_path
            .clone()
            .unwrap_or_else(|| s.path.to_vec());
            for _ in 0..2 {
                let original = expected.clone();
                for i in 1..expected.len().saturating_sub(1) {
                    expected[i].position = original[i].position.lerp(
                        original[i - 1].position.lerp(original[i + 1].position, 0.5),
                        0.35,
                    );
                }
            }
            refine(&mut s);
            assert_eq!(s.refined_path.as_ref().unwrap(), &expected);
            assert_eq!(s.raw, before.raw);
            assert_eq!(s.path, before.path);
            assert!(s.refinement_enabled);
        }
    }
    #[test]
    fn indexed_fragment_radii_match_brute_force_with_retraces_and_ties() {
        let path = (0..2048)
            .map(|i| PathPoint {
                position: Point::new(
                    (i as f32 * 0.09).sin() * 100.,
                    (i as f32 * 0.13).cos() * 50.,
                ),
                radius: i as f32 + 0.1,
            })
            .collect::<Vec<_>>();
        let mut indexed = path.iter().copied().enumerate().collect::<Vec<_>>();
        build_nearest_tree(&mut indexed, 0);
        for i in 0..300 {
            let position = Point::new(
                (i as f32 * 0.17).cos() * 110.,
                (i as f32 * 0.11).sin() * 60.,
            );
            let nearest = path
                .iter()
                .min_by(|a, b| {
                    a.position
                        .distance(position)
                        .total_cmp(&b.position.distance(position))
                })
                .unwrap();
            assert_eq!(nearest_radius(&indexed, position), nearest.radius);
        }
        let tied = [
            PathPoint {
                position: Point::new(-1., 0.),
                radius: 2.,
            },
            PathPoint {
                position: Point::new(1., 0.),
                radius: 7.,
            },
            PathPoint {
                position: Point::new(-1., 0.),
                radius: 9.,
            },
        ];
        let mut indexed = tied.iter().copied().enumerate().collect::<Vec<_>>();
        build_nearest_tree(&mut indexed, 0);
        assert_eq!(nearest_radius(&indexed, Point::default()), 2.);
        assert_eq!(nearest_radius(&indexed, Point::new(-1., 0.)), 2.);
    }
    #[test]
    fn swept_hit_crosses_sparse_segments_and_handles_degenerate_sweeps() {
        let mut s = stroke();
        s.path = Arc::new(
            vec![
                PathPoint {
                    position: Point::new(0., 0.),
                    radius: 1.,
                },
                PathPoint {
                    position: Point::new(100., 0.),
                    radius: 1.,
                },
            ]
            .into(),
        );
        for transform in [
            Transform::default(),
            Transform::translate(100., 200.).compose(Transform::around(Point::default(), 2., 0.6)),
        ] {
            s.transform = transform;
            let apply = |x, y| transform.apply(Point::new(x, y));
            let scale = transform.scale();
            assert!(swept_hit(
                &s,
                apply(50., -10.),
                apply(50., 10.),
                0.5 * scale
            ));
            assert!(swept_hit(&s, apply(50., 1.), apply(50., 1.), 0.5 * scale));
            assert!(!swept_hit(&s, apply(50., 3.), apply(60., 3.), 0.5 * scale));
            assert!(!swept_hit(
                &s,
                apply(110., -10.),
                apply(110., 10.),
                0.5 * scale
            ));
        }
    }
    #[test]
    fn sparse_tapers_do_not_hit_near_the_narrow_end_or_miss_the_wide_cap() {
        let mut s = stroke();
        s.path = Arc::new(
            vec![
                PathPoint {
                    position: Point::new(0., 0.),
                    radius: 1.,
                },
                PathPoint {
                    position: Point::new(100., 0.),
                    radius: 20.,
                },
            ]
            .into(),
        );
        for transform in [
            Transform::default(),
            Transform::translate(200., 100.).compose(Transform::around(Point::default(), 2., 0.4)),
        ] {
            s.transform = transform;
            let apply = |x, y| transform.apply(Point::new(x, y));
            let radius = 0.5 * transform.scale();
            assert!(!swept_hit(&s, apply(5., 10.), apply(10., 10.), radius));
            assert!(!hit_stroke(&s, apply(5., 10.), radius));
            assert!(swept_hit(&s, apply(90., 10.), apply(95., 10.), radius));
            assert!(hit_stroke(&s, apply(119., 0.), radius));
            assert!(!hit_stroke(&s, apply(122., 0.), radius));
            assert!(swept_hit(&s, apply(50., -30.), apply(50., 30.), radius));
        }
        // A radius jump steeper than travel is contained by the larger disk.
        assert!(hit_tapered_point(
            Point::new(0., 4.),
            Point::default(),
            Point::new(1., 0.),
            1.,
            5.,
            0.
        ));
    }
    #[test]
    fn tapered_sweeps_agree_with_dense_disk_union_away_from_the_boundary() {
        let mut s = stroke();
        for (ra, rb) in [(1., 20.), (20., 1.), (1., 150.), (4., 4.)] {
            s.path = Arc::new(
                vec![
                    PathPoint {
                        position: Point::default(),
                        radius: ra,
                    },
                    PathPoint {
                        position: Point::new(100., 0.),
                        radius: rb,
                    },
                ]
                .into(),
            );
            for i in 0..64 {
                let a = Point::new(
                    (i as f32 * 0.37).sin() * 80. + 50.,
                    (i as f32 * 0.23).cos() * 40.,
                );
                let b = Point::new(
                    a.x + (i as f32 * 0.67).cos() * 20.,
                    a.y + (i as f32 * 0.13).sin() * 25.,
                );
                let radius = 0.5;
                let clearance = (0..=2048)
                    .map(|j| {
                        let t = j as f32 / 2048.;
                        segment_distance(Point::new(t * 100., 0.), a, b)
                            - (radius + ra + (rb - ra) * t)
                    })
                    .fold(f32::INFINITY, f32::min);
                // The sampled oracle can differ from the continuous minimum by
                // at most the travel/radius change in one subdivision.
                if clearance.abs() > 0.1 {
                    assert_eq!(
                        swept_hit(&s, a, b, radius),
                        clearance < 0.,
                        "radii={ra},{rb}, sweep={a:?}->{b:?}, clearance={clearance}"
                    );
                }
            }
        }
    }
}

/// Cached opaque chunks overlap by their shared round endpoint. Translucent
/// ink must use one compound fill for the entire active stroke instead.
pub fn outline_chunk(path: &[PathPoint], start: usize, end: usize) -> Vec<Vec<Point>> {
    if path.is_empty() || start >= path.len() {
        return vec![];
    }
    outline(&path[start..=end.min(path.len() - 1).max(start)])
}

/// Cut a swept capsule from the visible path. Every resulting object retains
/// the entire original raw trace and processed path for non-destructive editing.
pub fn cut_segment(
    stroke: &InkStroke,
    a_doc: Point,
    b_doc: Point,
    radius_doc: f32,
) -> Vec<InkStroke> {
    let doc_sweep = Rect::from_points([a_doc, b_doc]).expand(radius_doc);
    if !stroke.bounds().intersects(doc_sweep) {
        return vec![stroke.clone()];
    }
    let Some(inv) = stroke.transform.inverse() else {
        return vec![stroke.clone()];
    };
    let isotropic = is_isotropic(stroke.transform);
    let t = stroke.transform;
    let a_local = inv.apply(a_doc);
    let b_local = inv.apply(b_doc);
    let local_scale = t.scale().max(0.001);
    let radius_local = radius_doc / local_scale;
    let max_inv_scale = inv.a.hypot(inv.b).max(inv.c.hypot(inv.d)).max(0.001);
    let local_cull_r = if isotropic {
        radius_local
    } else {
        radius_doc * max_inv_scale
    };
    let sweep_bounds = Rect::from_points([a_local, b_local]).expand(local_cull_r);
    let mut runs: Vec<Vec<PathPoint>> = vec![];
    // Resample only segments whose AABB intersects the eraser sweep so untouched
    // portions of the stroke never bloat in point count.
    let path = stroke.display_path();
    let mut run = Vec::with_capacity(path.len().min(4096));
    let mut removed = false;
    let hits = |p: PathPoint| -> bool {
        if p.position.x < sweep_bounds.min.x - p.radius
            || p.position.x > sweep_bounds.max.x + p.radius
            || p.position.y < sweep_bounds.min.y - p.radius
            || p.position.y > sweep_bounds.max.y + p.radius
        {
            return false;
        }
        if isotropic {
            segment_distance(p.position, a_local, b_local) <= radius_local + p.radius
        } else {
            let c = t.apply(p.position);
            let q = closest_on_segment(c, a_doc, b_doc);
            (q.x - c.x).hypot(q.y - c.y)
                <= radius_doc + directional_brush_radius(t, p.radius, q.x - c.x, q.y - c.y)
        }
    };
    let mut consume = |p: PathPoint| {
        if hits(p) {
            removed = true;
            if !run.is_empty() {
                runs.push(std::mem::take(&mut run));
            }
        } else {
            run.push(p);
        }
    };
    if let Some(&p) = path.first() {
        consume(p);
    }
    for pair in path.windows(2) {
        let seg_r = pair[0].radius.max(pair[1].radius);
        let seg_bounds = Rect::from_points([pair[0].position, pair[1].position]).expand(seg_r);
        if !seg_bounds.intersects(sweep_bounds) {
            consume(pair[1]);
            continue;
        }
        let min_r = pair[0].radius.min(pair[1].radius);
        let step_size = ((local_cull_r + min_r) * 0.5).clamp(0.05, 2.0);
        let steps = (pair[0].position.distance(pair[1].position) / step_size)
            .ceil()
            .clamp(1., 10000.) as usize;
        for i in 1..=steps {
            let u = i as f32 / steps as f32;
            consume(PathPoint {
                position: pair[0].position.lerp(pair[1].position, u),
                radius: pair[0].radius + (pair[1].radius - pair[0].radius) * u,
            });
        }
    }
    if !removed {
        return vec![stroke.clone()];
    }
    if !run.is_empty() {
        runs.push(run);
    }
    runs.into_iter()
        .map(|run| {
            // Clone only the retained data. Existing fragments and refinements
            // can be large and are discarded in every newly cut piece.
            InkStroke {
                id: Id::new_v4(),
                raw: stroke.raw.clone(),
                path: stroke.path.clone(),
                style: stroke.style.clone(),
                transform: stroke.transform,
                created_at: stroke.created_at,
                fragment_path: Some(run),
                refined_path: None,
                refinement_enabled: false,
            }
        })
        .collect()
}
#[cfg(test)]
mod cut_tests {
    use super::*;
    #[test]
    fn cuts_sparse_and_refined_paths_without_mutating_originals() {
        let mut builder = StrokeBuilder::new(PenStyle::default());
        builder.push(StrokePoint::new(Point::new(0., 0.), 0.7, 0));
        builder.push(StrokePoint::new(Point::new(100., 0.), 0.7, 8));
        let mut original = builder.finish().unwrap();
        original.path = Arc::new(
            vec![
                PathPoint {
                    position: Point::new(0., 0.),
                    radius: 1.,
                },
                PathPoint {
                    position: Point::new(100., 0.),
                    radius: 1.,
                },
            ]
            .into(),
        );
        original.refined_path = Some(original.path.to_vec());
        original.refinement_enabled = true;
        original.transform = Transform::translate(50., 40.);
        let pieces = cut_segment(&original, Point::new(100., 20.), Point::new(100., 60.), 4.);
        assert_eq!(pieces.len(), 2);
        for part in &pieces {
            assert!(std::sync::Arc::ptr_eq(&original.raw, &part.raw));
            assert!(std::sync::Arc::ptr_eq(&original.path, &part.path));
            assert_eq!(part.transform, original.transform);
            assert_eq!(part.created_at, original.created_at);
            assert!(part.refined_path.is_none());
            assert!(!part.refinement_enabled);
            assert!(
                part.fragment_path
                    .as_ref()
                    .unwrap()
                    .iter()
                    .all(|p| p.position.distance(Point::new(50., 0.)) > 5.)
            );
        }
        let untouched = cut_segment(&original, Point::new(0., 200.), Point::new(200., 200.), 4.);
        assert_eq!(untouched, vec![original]);
    }
    #[test]
    fn segment_cut_preserves_originals_and_does_not_resurrect_on_restyle() {
        let mut b = StrokeBuilder::new(PenStyle::default());
        for i in 0..101 {
            b.push(StrokePoint::new(Point::new(i as f32, 20.), 0.8, i * 8));
        }
        let original = b.finish().unwrap();
        let mut pieces = cut_segment(&original, Point::new(50., 0.), Point::new(50., 40.), 5.);
        assert_eq!(pieces.len(), 2);
        for part in &mut pieces {
            assert_eq!(part.raw, original.raw);
            assert_eq!(part.path, original.path);
            part.style.width = 5.;
            rebuild(part);
            assert!(!hit_stroke(part, Point::new(50., 20.), 1.));
        }
    }
    #[test]
    fn opaque_chunks_share_round_endpoint_geometry() {
        let points = (0..1024)
            .map(|i| PathPoint {
                position: Point::new(i as f32, (i as f32 * 0.01).sin() * 30.),
                radius: 2.,
            })
            .collect::<Vec<_>>();
        let a = outline_chunk(&points, 256, 512);
        let b = outline_chunk(&points, 512, 768);
        let joint = points[512].position;
        assert!(a.iter().flatten().any(|p| p.distance(joint) <= 2.01));
        assert!(b.iter().flatten().any(|p| p.distance(joint) <= 2.01));
    }
}

#[cfg(test)]
mod contour_tests {
    use super::*;
    #[test]
    fn brush_contours_share_winding_even_at_zero_length_and_radius_jumps() {
        let points = [
            PathPoint {
                position: Point::new(10., 10.),
                radius: 2.,
            },
            PathPoint {
                position: Point::new(50., 10.),
                radius: 4.,
            },
            PathPoint {
                position: Point::new(10., 10.),
                radius: 2.,
            },
            PathPoint {
                position: Point::new(10., 10.),
                radius: 9.,
            },
            PathPoint {
                position: Point::new(12., 10.),
                radius: 1.,
            },
        ];
        for contour in outline(&points) {
            let area = contour
                .iter()
                .zip(contour.iter().cycle().skip(1))
                .take(contour.len())
                .map(|(a, b)| a.x * b.y - b.x * a.y)
                .sum::<f32>();
            assert!(
                area > 0.,
                "All contours must add coverage rather than cancel it"
            );
            assert!(contour.iter().all(|p| p.x.is_finite() && p.y.is_finite()));
        }

        // Verify scratch reuse across single-point and multi-point strokes matches `outline`
        // and that the trig-free semicircle caps match exact circle geometry.
        let mut scratch = OutlineScratch::default();
        let dot = [PathPoint {
            position: Point::new(5., 7.),
            radius: 3.,
        }];
        let mut dot_contours = Vec::new();
        visit_outline(&dot, &mut scratch, |c| dot_contours.push(c.to_vec()));
        let expected_dot = circle(dot[0].position, dot[0].radius, 32);
        assert_eq!(dot_contours.len(), 1);
        assert_eq!(dot_contours[0].len(), expected_dot.len());
        for (a, b) in dot_contours[0].iter().zip(&expected_dot) {
            assert!(a.distance(*b) < 1e-4, "dot cap mismatch: {a:?} vs {b:?}");
        }
        let mut reused = Vec::new();
        visit_outline(&points, &mut scratch, |c| reused.push(c.to_vec()));
        assert_eq!(reused, outline(&points));
    }
    #[test]
    fn rendering_simplification_bounds_position_and_pressure_error() {
        let input = (0..4096)
            .map(|i| PathPoint {
                position: Point::new(i as f32 * 1.2, (i as f32 * 0.025).sin() * 25.),
                radius: 2. + (i as f32 * 0.015).sin() * 0.5,
            })
            .collect::<Vec<_>>();
        let reduced = render_samples(&input);
        assert!(reduced.len() < input.len() / 2);
        for p in &input {
            let pair = reduced
                .windows(2)
                .find(|pair| {
                    pair[0].position.x <= p.position.x && pair[1].position.x >= p.position.x
                })
                .unwrap();
            let a = pair[0];
            let b = pair[1];
            let dx = b.position.x - a.position.x;
            let dy = b.position.y - a.position.y;
            let t = ((p.position.x - a.position.x) * dx + (p.position.y - a.position.y) * dy)
                / (dx * dx + dy * dy);
            let error = p.position.distance(a.position.lerp(b.position, t))
                + (p.radius - (a.radius + (b.radius - a.radius) * t)).abs();
            assert!(error <= 0.0301, "Render-only error {error}");
        }
        assert_eq!(input.len(), 4096);
    }
}

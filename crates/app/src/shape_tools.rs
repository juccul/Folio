use super::*;

pub(crate) struct JoinedShape {
    pub fit: folio_shapes::Fit,
    /// Joined objects in drawing order.
    pub previous: Vec<Arc<Object>>,
    pub sources: Vec<Id>,
}
struct JoinCandidate {
    object: Arc<Object>,
    points: Vec<Point>,
    sources: Vec<Id>,
}
/// Shortest drag, in screen pixels, that places a shape; less is a tap.
const MIN_SHAPE_DRAG: f32 = 4.;
/// Outline of a ready-made `kind` dragged from `start` to `end`, in the
/// vertex layout the freehand fitter produces. Lines and arrows run between
/// the two points; other shapes fill the box they span.
fn template(kind: ShapeKind, start: Point, end: Point) -> Vec<Point> {
    let r = Rect::from_points([start, end]);
    let c = r.center();
    let (l, t, rt, b) = (r.min.x, r.min.y, r.max.x, r.max.y);
    match kind {
        ShapeKind::Arrow => {
            let (tail, tip) = (start, end);
            let length = tail.distance(tip).max(0.001);
            let axis = Point::new((tip.x - tail.x) / length, (tip.y - tail.y) / length);
            let (depth, half) = (length * 0.2, length * 0.12);
            let arm = |sign: f32| {
                Point::new(
                    tip.x - axis.x * depth - axis.y * half * sign,
                    tip.y - axis.y * depth + axis.x * half * sign,
                )
            };
            vec![tail, tip, arm(-1.), tip, arm(1.)]
        }
        ShapeKind::Circle | ShapeKind::Ellipse => (0..=96)
            .map(|i| {
                let a = (i % 96) as f32 / 96. * std::f32::consts::TAU;
                Point::new(
                    c.x + r.width() / 2. * a.cos(),
                    c.y + r.height() / 2. * a.sin(),
                )
            })
            .collect(),
        ShapeKind::Triangle => {
            let top = Point::new(c.x, t);
            vec![top, Point::new(rt, b), Point::new(l, b), top]
        }
        ShapeKind::Diamond => {
            let top = Point::new(c.x, t);
            vec![top, Point::new(rt, c.y), Point::new(c.x, b), Point::new(l, c.y), top]
        }
        ShapeKind::Rectangle | ShapeKind::Square => vec![
            r.min,
            Point::new(rt, t),
            r.max,
            Point::new(l, b),
            r.min,
        ],
        ShapeKind::Line | ShapeKind::Arc | ShapeKind::Polyline => {
            vec![start, end]
        }
    }
}
impl Controller {
    /// Use the shape tool to place ready-made shapes of `kind`: each drag on
    /// the page draws one and selects it, until another tool or freehand
    /// drawing is chosen.
    pub fn choose_shape(&mut self, kind: ShapeKind) {
        if self.read_only() {
            return;
        }
        self.set_tool(Tool::Shape);
        self.shape_kind = Some(kind);
    }
    /// The outline of the ready-made shape being dragged, or `None` while the
    /// drag is too small to place one.
    pub fn dragged_shape(&self) -> Option<Vec<Point>> {
        let Some(Interaction::Shape { kind, start, end }) = &self.interaction else {
            return None;
        };
        self.shape_between(*kind, *start, *end)
    }
    fn shape_between(&self, kind: ShapeKind, start: Point, end: Point) -> Option<Vec<Point>> {
        let (dx, dy) = (end.x - start.x, end.y - start.y);
        let least = MIN_SHAPE_DRAG / self.session().viewport.zoom;
        let end = match kind {
            ShapeKind::Line | ShapeKind::Arrow => {
                if start.distance(end) < least {
                    return None;
                }
                end
            }
            ShapeKind::Square | ShapeKind::Circle => {
                // The longer side of the drag, as far as the page has room.
                let side = dx.abs().max(dy.abs());
                let corner = |side: f32| {
                    Point::new(start.x + side.copysign(dx), start.y + side.copysign(dy))
                };
                let room = self.clamp_to_page(corner(side));
                let side = (room.x - start.x).abs().min((room.y - start.y).abs());
                if side < least {
                    return None;
                }
                corner(side)
            }
            _ => {
                if dx.abs().min(dy.abs()) < least {
                    return None;
                }
                end
            }
        };
        Some(template(kind, start, end))
    }
    /// Add the ready-made shape dragged from `start` to `end` in the current
    /// ink, selected so it can be adjusted. Pressing away from it returns to
    /// the shape tool.
    pub(crate) fn place_shape(&mut self, kind: ShapeKind, start: Point, end: Point) {
        let Some(vertices) = self.shape_between(kind, start, end) else {
            return;
        };
        let shape = Shape {
            id: Id::new_v4(),
            kind,
            vertices,
            style: self.style.clone(),
            transform: Transform::default(),
            source_strokes: vec![],
        };
        let id = shape.id;
        self.commit(
            "Add shape",
            vec![Change::Object {
                page: self.page().id,
                id,
                before: None,
                after: Some(Arc::new(Object::Shape(shape))),
                index: self.page().order.len(),
            }],
        );
        self.session_mut().selection = HashSet::from([id]);
        self.borrow_lasso();
    }
    /// Join only recent, nearby, matching pen traces after an explicit shape
    /// intent (Shape tool or endpoint hold). Existing ink is never merged.
    /// A head and shaft may be one or two earlier traces (shaft and V head, or
    /// shaft and a separate barb); pairs are preferred over triples.
    pub(crate) fn joined_arrow(&self, stroke: &InkStroke) -> Option<JoinedShape> {
        let current = Object::Stroke(stroke.clone());
        let bounds = current.bounds();
        // A short barb may stop a small gap away from a much longer shaft.
        let candidates = self
            .session()
            .index
            .query(bounds.expand(bounds.width().hypot(bounds.height()) * 0.4 + 6.));
        let recent = self
            .page()
            .order
            .iter()
            .rev()
            // Ink already hidden behind a fitted shape is reached via that shape.
            .filter(|id| candidates.contains(id) && !self.session().index.is_hidden(id))
            .take(8)
            .filter_map(|id| self.join_candidate(id, stroke))
            .collect::<Vec<_>>();
        let new = stroke.raw.iter().map(|p| p.position()).collect::<Vec<_>>();
        let pairs = (0..recent.len()).map(|i| vec![i]);
        let triples =
            (0..recent.len()).flat_map(|i| (i + 1..recent.len()).map(move |j| vec![j, i]));
        pairs.chain(triples).find_map(|group| {
            let mut traces = group
                .iter()
                .map(|&i| recent[i].points.as_slice())
                .collect::<Vec<_>>();
            traces.push(&new);
            let fit = folio_shapes::fit_strokes(&traces)?;
            Some(JoinedShape {
                fit,
                previous: group.iter().map(|&i| recent[i].object.clone()).collect(),
                sources: group
                    .iter()
                    .flat_map(|&i| recent[i].sources.iter().copied())
                    .collect(),
            })
        })
    }
    fn join_candidate(&self, id: &Id, stroke: &InkStroke) -> Option<JoinCandidate> {
        let previous = self.page().objects.get(id)?;
        if previous.transform() != Transform::default() {
            return None;
        }
        let (points, sources, created, style) = match previous.as_ref() {
            Object::Stroke(s) => (
                s.raw.iter().map(|p| p.position()).collect::<Vec<_>>(),
                vec![s.id],
                s.created_at,
                &s.style,
            ),
            Object::Shape(s)
                if matches!(s.kind, ShapeKind::Line | ShapeKind::Polyline)
                    && s.source_strokes.len() == 1 =>
            {
                let Some(Object::Stroke(source)) = self
                    .page()
                    .objects
                    .get(&s.source_strokes[0])
                    .map(Arc::as_ref)
                else {
                    return None;
                };
                (
                    s.vertices.clone(),
                    s.source_strokes.clone(),
                    source.created_at,
                    &s.style,
                )
            }
            _ => return None,
        };
        if stroke.created_at.saturating_sub(created) > 5000 || style != &stroke.style {
            return None;
        }
        Some(JoinCandidate {
            object: previous.clone(),
            points,
            sources,
        })
    }
}

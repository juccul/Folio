use folio_document::Point;

#[inline]
pub(crate) fn distance_squared(p: Point, a: Point, b: Point) -> f32 {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let length = dx * dx + dy * dy;
    if length < 1e-10 {
        return p.distance_squared(a);
    }
    let t = (((p.x - a.x) * dx + (p.y - a.y) * dy) / length).clamp(0., 1.);
    let ex = p.x - (a.x + dx * t);
    let ey = p.y - (a.y + dy * t);
    ex * ex + ey * ey
}
pub(crate) fn clean(points: &[Point]) -> Option<Vec<Point>> {
    let mut out: Vec<Point> = Vec::with_capacity(points.len());
    const MIN_DIST2: f32 = 0.001 * 0.001;
    for &p in points {
        if !p.x.is_finite() || !p.y.is_finite() {
            return None;
        }
        if out.last().is_none_or(|last| last.distance_squared(p) > MIN_DIST2) {
            out.push(p);
        }
    }
    (out.len() >= 2).then_some(out)
}
pub(crate) fn length(points: &[Point]) -> f32 {
    points.windows(2).map(|p| p[0].distance(p[1])).sum()
}
pub(crate) fn resample(points: &[Point], count: usize) -> Vec<Point> {
    let total = length(points);
    let mut result = Vec::with_capacity(count);
    result.push(points[0]);
    let mut index = 0;
    let mut traversed = 0.;
    let mut segment_length = points[0].distance(points[1]);
    for i in 1..count - 1 {
        let at = total * i as f32 / (count - 1) as f32;
        while index + 2 < points.len() && traversed + segment_length < at {
            traversed += segment_length;
            index += 1;
            segment_length = points[index].distance(points[index + 1]);
        }
        let a = points[index];
        let b = points[index + 1];
        result.push(a.lerp(
            b,
            ((at - traversed) / segment_length.max(1e-8)).clamp(0., 1.),
        ));
    }
    result.push(*points.last().unwrap());
    result
}
pub(crate) fn axis(points: &[Point]) -> Point {
    let mean = mean(points);
    let (mut xx, mut yy, mut xy) = (0., 0., 0.);
    for p in points {
        let x = p.x - mean.x;
        let y = p.y - mean.y;
        xx += x * x;
        yy += y * y;
        xy += x * y;
    }
    let angle = 0.5 * (2. * xy).atan2(xx - yy);
    Point::new(angle.cos(), angle.sin())
}
pub(crate) fn mean(points: &[Point]) -> Point {
    Point::new(
        points.iter().map(|p| p.x).sum::<f32>() / points.len() as f32,
        points.iter().map(|p| p.y).sum::<f32>() / points.len() as f32,
    )
}
pub(crate) fn simplify(points: &[Point], epsilon: f32) -> Vec<Point> {
    if points.len() < 3 {
        return points.to_vec();
    }
    let mut out = Vec::with_capacity(16);
    out.push(points[0]);
    simplify_into(points, epsilon * epsilon, &mut out);
    out
}
fn simplify_into(points: &[Point], epsilon2: f32, out: &mut Vec<Point>) {
    let n = points.len();
    if n < 3 {
        out.push(points[n - 1]);
        return;
    }
    let first = points[0];
    let last = points[n - 1];
    let dx = last.x - first.x;
    let dy = last.y - first.y;
    let len2 = dx * dx + dy * dy;
    let inv_len2 = if len2 < 1e-10 { 0. } else { 1. / len2 };
    let mut best_i = 1;
    let mut best_d2 = -1.0_f32;
    for (i, &p) in points.iter().enumerate().take(n - 1).skip(1) {
        let d2 = if inv_len2 == 0. {
            p.distance_squared(first)
        } else {
            let t = (((p.x - first.x) * dx + (p.y - first.y) * dy) * inv_len2).clamp(0., 1.);
            let ex = p.x - (first.x + dx * t);
            let ey = p.y - (first.y + dy * t);
            ex * ex + ey * ey
        };
        if d2 >= best_d2 {
            best_d2 = d2;
            best_i = i;
        }
    }
    if best_d2 <= epsilon2 {
        out.push(last);
        return;
    }
    simplify_into(&points[..=best_i], epsilon2, out);
    simplify_into(&points[best_i..], epsilon2, out);
}
pub(crate) fn closed_corners(points: &[Point], epsilon: f32) -> Vec<Point> {
    let p0 = points[0];
    let far = points
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| p0.distance_squared(**a).total_cmp(&p0.distance_squared(**b)))
        .unwrap()
        .0;
    let epsilon2 = epsilon * epsilon;
    let mut result = Vec::with_capacity(16);
    result.push(points[0]);
    simplify_into(&points[..=far], epsilon2, &mut result);
    simplify_into(&points[far..], epsilon2, &mut result);
    if result.last().is_some_and(|p| p.distance_squared(result[0]) < 0.04) {
        result.pop();
    }
    // A starting point in the middle of an edge, or a small closure hook, must
    // not manufacture a fifth corner in an otherwise clear rectangle.
    loop {
        if result.len() <= 3 {
            break;
        }
        let count = result.len();
        let removable = (0..count).find(|&i| {
            distance_squared(
                result[i],
                result[(i + count - 1) % count],
                result[(i + 1) % count],
            ) < epsilon2
        });
        if let Some(i) = removable {
            result.remove(i);
        } else {
            break;
        }
    }
    result
}
pub(crate) fn residual(points: &[Point], vertices: &[Point], closed: bool) -> (f32, f32) {
    let edges = vertices.len() - usize::from(!closed);
    let mut errors = Vec::with_capacity(points.len());
    let mut sum = 0.0_f32;
    for &p in points {
        let mut best_d2 = f32::INFINITY;
        for i in 0..edges {
            let d2 = distance_squared(p, vertices[i], vertices[(i + 1) % vertices.len()]);
            if d2 < best_d2 {
                best_d2 = d2;
            }
        }
        let d = best_d2.sqrt();
        sum += d;
        errors.push(d);
    }
    let mean = sum / errors.len() as f32;
    let percentile = (errors.len() - 1) * 95 / 100;
    let (_, worst, _) = errors.select_nth_unstable_by(percentile, f32::total_cmp);
    (mean, *worst)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_residual_percentile_matches_sorted_errors() {
        let vertices = [Point::new(-10., 0.), Point::new(10., 0.)];
        for count in [1, 2, 20, 192] {
            let points = (0..count)
                .map(|i| Point::new(0., (i as f32 * 1.7).sin()))
                .collect::<Vec<_>>();
            let mut expected = points.iter().map(|p| p.y.abs()).collect::<Vec<_>>();
            let mean = expected.iter().sum::<f32>() / count as f32;
            expected.sort_by(f32::total_cmp);
            assert_eq!(
                residual(&points, &vertices, false),
                (mean, expected[(count - 1) * 95 / 100])
            );
        }
    }

    #[test]
    fn resampling_keeps_endpoints_and_handles_zero_length_segments() {
        let points = [
            Point::new(0., 0.),
            Point::new(0., 0.),
            Point::new(0., 10.),
            Point::new(0., 10.),
            Point::new(10., 10.),
        ];
        assert_eq!(
            resample(&points, 5),
            vec![
                Point::new(0., 0.),
                Point::new(0., 5.),
                Point::new(0., 10.),
                Point::new(5., 10.),
                Point::new(10., 10.)
            ]
        );
    }
}

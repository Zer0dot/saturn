/// Compute the convex hull of a set of points using Andrew's monotone chain algorithm.
/// Returns the hull points in counter-clockwise order.
pub fn convex_hull(points: &[(f64, f64)]) -> Vec<(f64, f64)> {
    if points.len() < 3 {
        return points.to_vec();
    }
    let mut sorted = points.to_vec();
    // `+ 0.0` folds -0.0 into 0.0 so same-x points still tie-break on y.
    sorted.sort_by(|a, b| {
        (a.0 + 0.0)
            .total_cmp(&(b.0 + 0.0))
            .then((a.1 + 0.0).total_cmp(&(b.1 + 0.0)))
    });
    let mut hull = half_hull(sorted.iter().copied());
    let mut upper = half_hull(sorted.iter().rev().copied());
    hull.pop();
    upper.pop();
    hull.extend(upper);
    hull
}

fn half_hull(points: impl Iterator<Item = (f64, f64)>) -> Vec<(f64, f64)> {
    let mut chain: Vec<(f64, f64)> = Vec::new();
    for p in points {
        while chain.len() >= 2 && cross(chain[chain.len() - 2], chain[chain.len() - 1], p) <= 0.0 {
            chain.pop();
        }
        chain.push(p);
    }
    chain
}

fn cross(o: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    (a.0 - o.0) * (b.1 - o.1) - (a.1 - o.1) * (b.0 - o.0)
}

#[cfg(test)]
mod tests {
    use super::convex_hull;

    #[test]
    fn hull_cases() {
        let ccw = vec![(0.0, 0.0), (2.0, 0.0), (2.0, 2.0), (0.0, 2.0)];
        for (points, expected) in [
            (
                vec![(0.0, 0.0), (0.0, 2.0), (1.0, 1.0), (2.0, 2.0), (2.0, 0.0)],
                ccw,
            ),
            (
                vec![(0.0, 0.0), (1.0, 0.0), (2.0, 0.0), (2.0, 2.0)],
                vec![(0.0, 0.0), (2.0, 0.0), (2.0, 2.0)],
            ),
            (vec![(3.0, 1.0), (0.0, 0.0)], vec![(3.0, 1.0), (0.0, 0.0)]),
            (
                vec![(-0.0, 2.0), (0.0, 0.0), (2.0, 0.0), (2.0, 2.0)],
                vec![(0.0, 0.0), (2.0, 0.0), (2.0, 2.0), (-0.0, 2.0)],
            ),
        ] {
            assert_eq!(convex_hull(&points), expected, "{points:?}");
        }
    }

    #[test]
    fn nan_input_does_not_panic() {
        convex_hull(&[(0.0, 0.0), (f64::NAN, 1.0), (2.0, 0.0), (1.0, 2.0)]);
    }
}

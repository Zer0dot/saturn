use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::f64::consts::TAU;

pub const RING_X: f64 = 141.;
pub const RING_Y: f64 = 75.;

/// Screen width, height and whether to show just a dot.
pub fn node_dims(zoom: f64) -> (f64, f64, bool) {
    if zoom < 0.515 {
        let side = (54. * zoom).min(29.);
        (side, side, true)
    } else {
        ((88. * zoom).min(72.), (57. * zoom).min(45.), false)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct MapNode {
    pub id: String,
    pub x: f64,
    pub y: f64,
    pub ring: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MapEdge {
    pub from: String,
    pub to: String,
    pub cycle: bool,
    start: Site,
    end: Site,
    control: (f64, f64),
}

impl MapEdge {
    pub fn path(&self, zoom: f64) -> String {
        let (w, h, _) = node_dims(zoom);
        let (cx, cy) = self.control;
        let clip = |site: Site| {
            let dx = cx - site.x;
            let dy = cy - site.y;
            let scale = (dx.abs() / (w / 2. + 2.)).max(dy.abs() / (h / 2. + 2.));
            let f = (1. / (zoom * scale)).min(0.87);
            (site.x + f * dx, site.y + f * dy)
        };
        let (x, y) = clip(self.start);
        let (u, v) = clip(self.end);
        format!("M{x:.2} {y:.2}Q{cx:.2} {cy:.2} {u:.2} {v:.2}")
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct MapLayout {
    pub nodes: Vec<MapNode>,
    pub edges: Vec<MapEdge>,
}

impl MapLayout {
    pub fn node(&self, id: &str) -> Option<&MapNode> {
        self.nodes.iter().find(|node| node.id == id)
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct Site {
    x: f64,
    y: f64,
    // Ring zero is unplaced.
    ring: usize,
}

impl Site {
    fn overlaps(self, other: Self) -> bool {
        other.ring != 0 && (self.x - other.x).abs() < 92. && (self.y - other.y).abs() < 59.
    }

    fn distance(self, other: Self) -> f64 {
        ((self.x - other.x) / 1.52).hypot(self.y - other.y)
    }
}

fn sites(ring: usize, count: usize, taken: &[Site]) -> impl Iterator<Item = Site> + '_ {
    (0..count)
        .map(move |i| {
            let theta =
                TAU * i as f64 / count as f64 + if ring.is_multiple_of(2) { 0.08 } else { 0. };
            Site {
                x: RING_X * ring as f64 * theta.cos(),
                y: RING_Y * ring as f64 * theta.sin(),
                ring,
            }
        })
        .filter(|p| !taken.iter().any(|&q| p.overlaps(q)))
}

fn arrange(positions: &mut [Site], neighbors: &[BTreeSet<usize>]) {
    let mut outer = positions.iter().map(|p| p.ring).max().unwrap_or(0);
    let incremental = outer != 0;
    let mut todo = Vec::new();
    let mut near = vec![0; positions.len()];
    for (i, p) in positions.iter().enumerate() {
        if p.ring == 0 {
            todo.push(i);
        } else {
            for &j in &neighbors[i] {
                near[j] += 1;
            }
        }
    }
    let mut slots = Vec::new();
    if incremental && !todo.is_empty() {
        for r in 1..=outer {
            slots.extend(sites(r, 24 * r, positions));
        }
    }
    while !todo.is_empty() {
        if slots.is_empty() || (incremental && !slots.iter().any(|p| p.ring > outer)) {
            let r = outer + 1;
            let count = if incremental {
                24 * r
            } else if r == 1 && todo.len() <= 14 {
                let hubs = neighbors.iter().filter(|a| a.len() > 1).count();
                todo.len().min(hubs.clamp(3, 6))
            } else {
                todo.len().min(6 * r)
            };
            slots.extend(sites(r, count, positions));
            if !incremental {
                outer = r;
            }
            if slots.is_empty() {
                continue;
            }
        }
        let priority = |i: usize| {
            let bonus = if incremental || outer > 1 {
                30 * near[i]
            } else {
                0
            };
            (Reverse(neighbors[i].len() + bonus), i)
        };
        let idx = (0..todo.len()).min_by_key(|&k| priority(todo[k])).unwrap();
        let i = todo.swap_remove(idx);
        let cost = |p: &Site| {
            neighbors[i]
                .iter()
                .map(|&j| positions[j])
                .filter(|q| q.ring != 0)
                .map(|q| p.distance(q))
                .sum::<f64>()
        };
        let p = *slots
            .iter()
            .min_by(|a, b| cost(a).total_cmp(&cost(b)))
            .unwrap();
        positions[i] = p;
        outer = outer.max(p.ring);
        slots.retain(|q| !q.overlaps(p));
        for &j in &neighbors[i] {
            near[j] += 1;
        }
    }
    if !incremental {
        improve(positions, neighbors);
    }
}

// Shorten links by swapping within a ring, never moving survivors.
fn improve(positions: &mut [Site], neighbors: &[BTreeSet<usize>]) {
    let energy = |i: usize, sites: &[Site]| {
        neighbors[i]
            .iter()
            .map(|&j| sites[i].distance(sites[j]))
            .sum::<f64>()
    };
    for _ in 0..4 {
        let mut changed = false;
        for i in 0..positions.len() {
            for j in i + 1..positions.len() {
                if positions[i].ring != positions[j].ring {
                    continue;
                }
                let before = energy(i, positions) + energy(j, positions);
                positions.swap(i, j);
                if before - energy(i, positions) - energy(j, positions) < 0.01 {
                    positions.swap(i, j);
                } else {
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
}

// Each edge tests up to 8 bends × 17 samples. Keep the small-map scan,
// but narrow larger maps to label centers within 45px of the sample.
struct Obstacles<'a> {
    sites: &'a [Site],
    sorted: bool,
}

impl Obstacles<'_> {
    fn blocked(&self, x: f64, y: f64, a: Site, b: Site) -> bool {
        let hit = |q: &Site| (q.y - y).abs() < 30. && *q != a && *q != b;
        if !self.sorted {
            return self.sites.iter().any(|q| (q.x - x).abs() < 45. && hit(q));
        }
        let first = self.sites.partition_point(|q| q.x - x <= -45.);
        self.sites[first..]
            .iter()
            .take_while(|q| q.x - x < 45.)
            .any(hit)
    }
}

fn route(a: Site, b: Site, reciprocal: bool, obstacles: &Obstacles<'_>) -> (f64, f64) {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let len = dx.hypot(dy);
    // Positive bends put opposite waits on opposite sides of the chord.
    let bends: &[f64] = if reciprocal {
        &[48., 88., 140., 210.]
    } else {
        &[10., -14., 50., -50., 104., -104., 170., -170.]
    };
    let mut best = (0., 0.);
    let mut low = f64::INFINITY;
    for &bend in bends {
        let cx = (a.x + b.x) / 2. - dy / len * bend;
        let cy = (a.y + b.y) / 2. + dx / len * bend;
        // The clipped tangent must reach past even a full-size label.
        if [a, b]
            .iter()
            .any(|p| (cx - p.x).abs() * 0.87 < 45. && (cy - p.y).abs() * 0.87 < 30.)
        {
            continue;
        }
        let mut score = bend.abs() * 0.05;
        for step in 0..17 {
            let t = 0.06 + 0.055 * step as f64;
            let s = 1. - t;
            let x = a.x * s * s + 2. * cx * s * t + b.x * t * t;
            let y = a.y * s * s + 2. * cy * s * t + b.y * t * t;
            if obstacles.blocked(x, y, a, b) {
                score += 100.;
                if score >= low {
                    break;
                }
            }
        }
        if score < low {
            low = score;
            best = (cx, cy);
            if score < 100. {
                break;
            }
        }
    }
    best
}

pub fn layout(
    members: &BTreeSet<String>,
    pairs: &BTreeSet<(String, String)>,
    previous: Option<&MapLayout>,
) -> MapLayout {
    let index: BTreeMap<_, _> = members
        .iter()
        .enumerate()
        .map(|(i, id)| (id.as_str(), i))
        .collect();
    let mut outgoing: BTreeMap<_, BTreeSet<_>> =
        index.keys().map(|&id| (id, BTreeSet::new())).collect();
    let mut neighbors = vec![BTreeSet::new(); members.len()];
    for (from, to) in pairs {
        let (Some(&i), Some(&j)) = (index.get(from.as_str()), index.get(to.as_str())) else {
            continue;
        };
        if i != j {
            outgoing.get_mut(from.as_str()).unwrap().insert(to.as_str());
            neighbors[i].insert(j);
            neighbors[j].insert(i);
        }
    }
    let mut positions = vec![Site::default(); members.len()];
    if let Some(last) = previous {
        for n in &last.nodes {
            if let Some(&i) = index.get(n.id.as_str()) {
                positions[i] = Site {
                    x: n.x,
                    y: n.y,
                    ring: n.ring,
                };
            }
        }
    }
    arrange(&mut positions, &neighbors);
    let nodes = members
        .iter()
        .zip(&positions)
        .map(|(id, p)| MapNode {
            id: id.clone(),
            x: p.x,
            y: p.y,
            ring: p.ring,
        })
        .collect();
    let mut component = vec![0; members.len()];
    for (c, group) in crate::work_graph::strongly_connected(&outgoing)
        .into_iter()
        .enumerate()
    {
        for id in group {
            component[index[id]] = c;
        }
    }
    let mut by_x;
    let obstacles = if positions.len() < 64 {
        Obstacles {
            sites: &positions,
            sorted: false,
        }
    } else {
        by_x = positions.clone();
        by_x.sort_unstable_by(|a, b| a.x.total_cmp(&b.x));
        Obstacles {
            sites: &by_x,
            sorted: true,
        }
    };
    let mut edges = Vec::new();
    for (&from, targets) in &outgoing {
        for &to in targets {
            let (i, j) = (index[from], index[to]);
            let (start, end) = (positions[i], positions[j]);
            edges.push(MapEdge {
                from: from.to_owned(),
                to: to.to_owned(),
                cycle: component[i] == component[j],
                start,
                end,
                control: route(start, end, outgoing[to].contains(from), &obstacles),
            });
        }
    }
    MapLayout { nodes, edges }
}

#[test]
fn indexed_routing_matches_full_scan_including_reciprocal_bends() {
    let sites: Vec<_> = (1..=6)
        .flat_map(|ring| sites(ring, 6 * ring, &[]))
        .collect();
    let mut by_x = sites.clone();
    by_x.sort_unstable_by(|a, b| a.x.total_cmp(&b.x));
    let scan = Obstacles {
        sites: &sites,
        sorted: false,
    };
    let index = Obstacles {
        sites: &by_x,
        sorted: true,
    };
    for &start in sites.iter().take(6) {
        for &end in &sites[6..] {
            for reciprocal in [true, false] {
                assert_eq!(
                    route(start, end, reciprocal, &scan),
                    route(start, end, reciprocal, &index)
                );
            }
        }
    }
}

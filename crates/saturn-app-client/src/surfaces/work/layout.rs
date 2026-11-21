use std::collections::{BTreeMap, BTreeSet};

/// Column width, row height and node width in map pixels.
pub const COLUMN: f64 = 96.;
pub const ROW: f64 = 74.;
pub const NODE_WIDTH: f64 = 84.;
const AVATAR: f64 = 12.;
const GUTTER: f64 = 22.;
/// Reserved bottom strip for the zoom hint; no node overlaps it.
pub const HINT_STRIP: f64 = 26.;
pub const MAX_VIEWPORT: f64 = 260.;

#[derive(Clone, Debug, PartialEq)]
pub struct MapNode {
    pub id: String,
    pub layer: usize,
    /// Node box top-left in map pixels.
    pub left: f64,
    pub top: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MapEdge {
    /// Waiting agent.
    pub from: String,
    /// Awaited agent.
    pub to: String,
    /// Closes a cycle; routed around the right side.
    pub back: bool,
    /// SVG path data (orthogonal: down, across, down).
    pub path: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MapLayout {
    pub width: f64,
    pub height: f64,
    pub nodes: Vec<MapNode>,
    pub edges: Vec<MapEdge>,
    /// Horizontal span of the node boxes and routed arrows, not the plane.
    pub(super) content_x: (f64, f64),
}

impl MapLayout {
    /// Visible canvas height: content up to 260px plus the hint strip.
    pub fn viewport_height(&self) -> f64 {
        (self.height + 28.).min(MAX_VIEWPORT) + HINT_STRIP
    }

    pub fn node(&self, id: &str) -> Option<&MapNode> {
        self.nodes.iter().find(|node| node.id == id)
    }
}

/// Lays out a wait group from its members and direct open-callback pairs
/// (`waiter → awaited`) only. The result never depends on selection or input
/// order; `working` only nudges arrowheads clear of the orbit ring.
pub fn layout(
    members: &BTreeSet<String>,
    pairs: &BTreeSet<(String, String)>,
    working: &BTreeSet<String>,
) -> MapLayout {
    let group: Vec<&str> = members.iter().map(String::as_str).collect();
    // Direct waits within the group, as references into `members`.
    let adj: BTreeMap<&str, Vec<&str>> = group
        .iter()
        .map(|k| {
            let outs = group
                .iter()
                .copied()
                .filter(|t| t != k && pairs.contains(&((*k).to_owned(), (*t).to_owned())))
                .collect();
            (*k, outs)
        })
        .collect();
    let has_incoming = |k: &str| adj.values().any(|outs| outs.contains(&k));

    // Back edges by DFS from sorted sources, then any remaining members.
    #[derive(Clone, Copy, PartialEq)]
    enum Visit {
        Open,
        Done,
    }
    fn dfs<'a>(
        k: &'a str,
        adj: &BTreeMap<&'a str, Vec<&'a str>>,
        state: &mut BTreeMap<&'a str, Visit>,
        order: &mut Vec<&'a str>,
        back: &mut BTreeSet<(&'a str, &'a str)>,
    ) {
        state.insert(k, Visit::Open);
        order.push(k);
        for &c in &adj[k] {
            match state.get(c) {
                Some(Visit::Open) => {
                    back.insert((k, c));
                }
                Some(Visit::Done) => {}
                None => dfs(c, adj, state, order, back),
            }
        }
        state.insert(k, Visit::Done);
    }
    let mut state = BTreeMap::new();
    let mut order = Vec::new();
    let mut back = BTreeSet::new();
    let starts = group
        .iter()
        .copied()
        .filter(|k| !has_incoming(k))
        .chain(group.iter().copied());
    for k in starts {
        if !state.contains_key(k) {
            dfs(k, &adj, &mut state, &mut order, &mut back);
        }
    }
    let rank = |k: &str| order.iter().position(|o| *o == k).unwrap_or(usize::MAX);
    let parents = |k: &str| -> Vec<&str> {
        group
            .iter()
            .copied()
            .filter(|p| adj[p].contains(&k) && !back.contains(&(*p, k)))
            .collect()
    };

    // Longest path over forward edges; down = waits on.
    let mut level: BTreeMap<&str, usize> = BTreeMap::new();
    fn level_of<'a>(
        k: &'a str,
        parents: &dyn Fn(&str) -> Vec<&'a str>,
        level: &mut BTreeMap<&'a str, usize>,
    ) -> usize {
        if let Some(l) = level.get(k) {
            return *l;
        }
        let l = parents(k)
            .into_iter()
            .map(|p| level_of(p, parents, level) + 1)
            .max()
            .unwrap_or(0);
        level.insert(k, l);
        l
    }
    for k in &group {
        level_of(k, &parents, &mut level);
    }
    let depth = level.values().copied().max().map_or(0, |l| l + 1);
    let mut layers: Vec<Vec<&str>> = vec![Vec::new(); depth];
    for k in &group {
        layers[level[k]].push(k);
    }
    for layer in &mut layers {
        layer.sort_by_key(|k| rank(k));
    }

    let base_width = layers.iter().map(Vec::len).max().unwrap_or(0) as f64 * COLUMN;
    let mut x: BTreeMap<&str, f64> = BTreeMap::new();
    for (i, layer) in layers.iter().enumerate() {
        let mut xs: Vec<f64> = layer
            .iter()
            .enumerate()
            .map(|(j, k)| {
                let all = parents(k);
                let near: Vec<_> = all
                    .iter()
                    .filter(|p| level[**p] + 1 == i)
                    .copied()
                    .collect();
                let ps = if near.is_empty() { all } else { near };
                if i > 0 && !ps.is_empty() {
                    ps.iter().map(|p| x[p]).sum::<f64>() / ps.len() as f64
                } else {
                    (j as f64 + 0.5) * base_width / layer.len() as f64
                }
            })
            .collect();
        let mut idx: Vec<usize> = (0..xs.len()).collect();
        idx.sort_by(|a, b| xs[*a].total_cmp(&xs[*b]).then(a.cmp(b)));
        let mut prev = f64::NEG_INFINITY;
        for j in idx {
            xs[j] = xs[j].max(prev + COLUMN);
            prev = xs[j];
        }
        let lo = xs.iter().copied().fold(f64::INFINITY, f64::min);
        let hi = xs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let shift = if lo < COLUMN / 2. {
            COLUMN / 2. - lo
        } else if hi > base_width - COLUMN / 2. {
            base_width - COLUMN / 2. - hi
        } else {
            0.
        };
        for (k, xv) in layer.iter().zip(xs) {
            x.insert(k, xv + shift);
        }
    }

    struct Raw<'a> {
        f: &'a str,
        t: &'a str,
        back: bool,
    }
    let raw: Vec<Raw> = group
        .iter()
        .flat_map(|f| {
            adj[f].iter().map(|&t| Raw {
                f,
                t,
                back: back.contains(&(*f, t)),
            })
        })
        .collect();
    let blocked = |e: &Raw| {
        !e.back
            && level[e.t] > level[e.f] + 1
            && group.iter().any(|k| {
                level[k] > level[e.f]
                    && level[k] < level[e.t]
                    && (x[k] - x[e.f]).abs() < NODE_WIDTH / 2. + 4.
            })
    };
    let right = |e: &Raw| x[e.f] >= base_width / 2.;
    let skip_left: Vec<usize> = (0..raw.len())
        .filter(|i| blocked(&raw[*i]) && !right(&raw[*i]))
        .collect();
    let skip_right: Vec<usize> = (0..raw.len())
        .filter(|i| blocked(&raw[*i]) && right(&raw[*i]))
        .collect();
    let gutter = if skip_left.is_empty() { 0. } else { GUTTER };
    let cx = |k: &str| x[k] + gutter;
    let cy = |k: &str| level[k] as f64 * ROW + 16.;

    let mut content_x =
        group
            .iter()
            .map(|k| cx(k))
            .fold((f64::INFINITY, f64::NEG_INFINITY), |(left, right), x| {
                (
                    left.min(x - NODE_WIDTH / 2.),
                    right.max(x + NODE_WIDTH / 2.),
                )
            });
    if group.is_empty() {
        content_x = (0., 0.);
    }
    let edges = raw
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let (x1, x2) = (cx(e.f), cx(e.t));
            let path = if e.back {
                let r = x1.max(x2) + NODE_WIDTH / 2. + 6.;
                content_x.1 = content_x.1.max(r);
                let (ya, yb) = (cy(e.f), cy(e.t));
                format!(
                    "M{} {ya} H{} Q{r} {ya} {r} {} V{} Q{r} {yb} {} {yb} H{}",
                    x1 + AVATAR,
                    r - 8.,
                    ya - 8.,
                    yb + 8.,
                    r - 8.,
                    x2 + AVATAR + 4.
                )
            } else {
                let y1 = cy(e.f) + 32.;
                let y2 = cy(e.t) - AVATAR - if working.contains(e.t) { 15. } else { 10. };
                let ym = y2 - 9.;
                let lane = |set: &[usize], base: f64| {
                    set.iter()
                        .position(|j| *j == i)
                        .map(|n| base + n as f64 * 6.)
                };
                match lane(&skip_right, base_width + gutter + 8.).or_else(|| lane(&skip_left, 8.)) {
                    Some(g) => {
                        content_x.0 = content_x.0.min(g);
                        content_x.1 = content_x.1.max(g);
                        format!("M{x1} {y1} V{} H{g} V{ym} H{x2} V{y2}", y1 + 8.)
                    }
                    None => format!("M{x1} {y1} V{ym} H{x2} V{y2}"),
                }
            };
            MapEdge {
                from: e.f.into(),
                to: e.t.into(),
                back: e.back,
                path,
            }
        })
        .collect();
    let nodes = group
        .iter()
        .map(|k| MapNode {
            id: (*k).into(),
            layer: level[k],
            left: cx(k) - NODE_WIDTH / 2.,
            top: cy(k) - 16.,
        })
        .collect();
    MapLayout {
        width: base_width
            + gutter
            + NODE_WIDTH / 2.
            + 10.
            + if skip_right.is_empty() { 0. } else { 16. },
        height: (depth.max(1) - 1) as f64 * ROW + 54.,
        nodes,
        edges,
        content_x,
    }
}

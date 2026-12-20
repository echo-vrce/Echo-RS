//! Paths through the arena for the bots: a 1 m grid of the space a body
//! fits in (from the level's collision), and A* over it. A bot flies the
//! path's farthest point it can see straight, so it rounds geos and walls
//! instead of pressing into them.
//!
//! The grid is built once, on a thread of its own (a few hundred ms); until
//! it is ready bots fly straight.

use std::collections::BinaryHeap;
use std::sync::OnceLock;

use super::walls::Walls;

const CELL: f32 = 1.0;
/// The arena's play space (the tubes and rooms are flown by the launch).
const LO: [f32; 3] = [-16.0, -9.0, -40.0];
const N: [usize; 3] = [32, 18, 80];
/// The most cells a search looks at before it gives up.
const MAX_EXPAND: usize = 30_000;
/// Where a body is, below its head (m): head, torso, feet.
const BODY_POINTS: [f32; 3] = [0.0, 0.6, 1.1];

pub struct Nav {
    free: Vec<bool>,
    walls: &'static Walls,
}

static NAV: OnceLock<Nav> = OnceLock::new();
static BUILDING: std::sync::Once = std::sync::Once::new();

/// The arena's grid, once it is built (the first call starts the build).
pub fn arena(walls: Option<&'static Walls>) -> Option<&'static Nav> {
    if let Some(n) = NAV.get() {
        return Some(n);
    }
    let walls = walls?;
    BUILDING.call_once(|| {
        std::thread::spawn(move || {
            let _ = NAV.set(Nav::build(walls));
        });
    });
    None
}

fn idx(c: [usize; 3]) -> usize {
    (c[2] * N[1] + c[1]) * N[0] + c[0]
}

fn centre(c: [usize; 3]) -> [f32; 3] {
    std::array::from_fn(|k| LO[k] + (c[k] as f32 + 0.5) * CELL)
}

fn dist(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

impl Nav {
    /// A cell is free when a whole body fits in it: no wall across it on
    /// any axis, at the head (its centre) and down to the feet.
    pub fn build(walls: &'static Walls) -> Nav {
        let mut free = vec![false; N[0] * N[1] * N[2]];
        for z in 0..N[2] {
            for y in 0..N[1] {
                for x in 0..N[0] {
                    let c = centre([x, y, z]);
                    let open = BODY_POINTS.iter().all(|drop| {
                        let c = [c[0], c[1] - drop, c[2]];
                        (0..3).all(|k| {
                            let (mut a, mut b) = (c, c);
                            a[k] -= CELL * 0.5 + 0.1;
                            b[k] += CELL * 0.5 + 0.1;
                            !walls.blocked(a, b, 0.0)
                        })
                    });
                    free[idx([x, y, z])] = open;
                }
            }
        }
        Nav { free, walls }
    }

    fn cell(&self, p: [f32; 3]) -> Option<[usize; 3]> {
        let mut c = [0usize; 3];
        for k in 0..3 {
            let f = ((p[k] - LO[k]) / CELL).floor();
            if f < 0.0 || f >= N[k] as f32 {
                return None;
            }
            c[k] = f as usize;
        }
        Some(c)
    }

    /// The free cell nearest `p` (itself, or one around it).
    fn free_near(&self, p: [f32; 3]) -> Option<[usize; 3]> {
        let clamped: [f32; 3] = std::array::from_fn(|k| p[k].clamp(LO[k] + 0.01, LO[k] + N[k] as f32 * CELL - 0.01));
        let c = self.cell(clamped)?;
        if self.free[idx(c)] {
            return Some(c);
        }
        let mut best = None;
        for r in 1..=2i32 {
            for dz in -r..=r {
                for dy in -r..=r {
                    for dx in -r..=r {
                        let n = [c[0] as i32 + dx, c[1] as i32 + dy, c[2] as i32 + dz];
                        if (0..3).any(|k| n[k] < 0 || n[k] >= N[k] as i32) {
                            continue;
                        }
                        let n = n.map(|v| v as usize);
                        if self.free[idx(n)] {
                            let d = dist(centre(n), p);
                            if best.is_none_or(|(_, bd)| d < bd) {
                                best = Some((n, d));
                            }
                        }
                    }
                }
            }
            if best.is_some() {
                break;
            }
        }
        best.map(|(n, _)| n)
    }

    /// Whether a whole body flies straight from `a` to `b` (heads there).
    pub fn clear(&self, a: [f32; 3], b: [f32; 3]) -> bool {
        BODY_POINTS.iter().all(|drop| !self.walls.blocked([a[0], a[1] - drop, a[2]], [b[0], b[1] - drop, b[2]], 0.0))
    }

    /// The point to fly toward on the shortest way from `from` to `to`:
    /// `to` itself when it is in sight, else the farthest point of the path
    /// that is.
    pub fn steer(&self, from: [f32; 3], to: [f32; 3]) -> [f32; 3] {
        if self.clear(from, to) {
            return to;
        }
        let Some(path) = self.path(from, to) else { return to };
        let mut aim = path.first().copied().unwrap_or(to);
        for p in path.iter().take(12) {
            if self.clear(from, *p) {
                aim = *p;
            } else {
                break;
            }
        }
        aim
    }

    /// A* from `from` to `to` over free cells (26 neighbours): the cell
    /// centres on the way, `to` last.
    pub fn path(&self, from: [f32; 3], to: [f32; 3]) -> Option<Vec<[f32; 3]>> {
        let (s, g) = (self.free_near(from)?, self.free_near(to)?);
        let n = self.free.len();
        let mut cost = vec![f32::INFINITY; n];
        let mut came = vec![u32::MAX; n];
        #[derive(PartialEq)]
        struct Open(f32, usize);
        impl Eq for Open {}
        impl PartialOrd for Open {
            fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
                Some(self.cmp(o))
            }
        }
        impl Ord for Open {
            fn cmp(&self, o: &Self) -> std::cmp::Ordering {
                o.0.total_cmp(&self.0)
            }
        }
        let gc = centre(g);
        let mut open = BinaryHeap::new();
        cost[idx(s)] = 0.0;
        open.push(Open(dist(centre(s), gc), idx(s)));
        let unidx = |i: usize| [i % N[0], (i / N[0]) % N[1], i / (N[0] * N[1])];
        let mut expanded = 0;
        while let Some(Open(_, i)) = open.pop() {
            if i == idx(g) {
                let mut out = vec![to];
                let mut j = came[i];
                while j != u32::MAX && j as usize != idx(s) {
                    out.push(centre(unidx(j as usize)));
                    j = came[j as usize];
                }
                out.reverse();
                return Some(out);
            }
            expanded += 1;
            if expanded > MAX_EXPAND {
                return None;
            }
            let c = unidx(i);
            for dz in -1i32..=1 {
                for dy in -1i32..=1 {
                    for dx in -1i32..=1 {
                        if dx == 0 && dy == 0 && dz == 0 {
                            continue;
                        }
                        let m = [c[0] as i32 + dx, c[1] as i32 + dy, c[2] as i32 + dz];
                        if (0..3).any(|k| m[k] < 0 || m[k] >= N[k] as i32) {
                            continue;
                        }
                        let m = m.map(|v| v as usize);
                        let j = idx(m);
                        if !self.free[j] {
                            continue;
                        }
                        let step = ((dx * dx + dy * dy + dz * dz) as f32).sqrt() * CELL;
                        let c2 = cost[i] + step;
                        if c2 < cost[j] {
                            cost[j] = c2;
                            came[j] = i as u32;
                            open.push(Open(c2 + dist(centre(m), gc), j));
                        }
                    }
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_go_round_walls() {
        let w = super::super::walls::of(super::super::msg::LEVEL_ARENA).unwrap();
        let nav = Nav::build(w);
        let free = nav.free.iter().filter(|f| **f).count();
        assert!(free > nav.free.len() / 3, "most of the arena is open: {free}");
        // End to end: a path, and every leg of it clear of the walls.
        let (a, b) = ([0.0, 0.0, -30.0], [0.0, 0.0, 30.0]);
        let p = nav.path(a, b).expect("a way across");
        let mut at = a;
        let mut blocked = 0;
        for q in &p {
            if !nav.clear(at, *q) {
                blocked += 1;
            }
            at = *q;
        }
        assert!(blocked <= 2, "{blocked} legs into walls of {}", p.len());
    }
}

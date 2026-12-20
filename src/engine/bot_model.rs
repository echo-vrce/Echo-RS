//! The bot's play model: a network trained on real players' arena matches
//! (`tools/bot_data`: EchoReplay recordings → `extract.py` → `dataset.py` →
//! `train.py`). From the situation as a player sees it, it gives where a
//! human would be 0.5 s and 1.0 s later, the chance a human holding the disc
//! lets go now, and how they throw it.
//!
//! Everything is seen from the player's own side: orange is turned 180°
//! about the vertical, so every player defends -z (the arena is the same
//! both ways round). [`features`] must build exactly what `dataset.py`
//! builds; the tests check the network against the trainer's own outputs.

use std::sync::OnceLock;

pub const MATES: usize = 3;
pub const OPPS: usize = 4;
pub const FEATURES: usize = 6 + 7 + 4 + 2 + 1 + 8 * (MATES + OPPS);
const POS: f32 = 30.0;
const VEL: f32 = 5.0;

/// Who has the disc, as a player sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holder {
    Free,
    Me,
    Mate,
    Foe,
}

/// Another player, as the bot sees them (world frame).
#[derive(Clone, Copy, Debug)]
pub struct Seen {
    pub pos: [f32; 3],
    pub vel: [f32; 3],
    pub mate: bool,
    pub has_disc: bool,
}

/// The bot's situation (world frame); `orange` turns it to the bot's side.
pub struct Situation<'a> {
    pub orange: bool,
    pub pos: [f32; 3],
    pub vel: [f32; 3],
    pub disc: [f32; 3],
    pub disc_vel: [f32; 3],
    pub holder: Holder,
    /// The round start (in the room or the tube), else play.
    pub start: bool,
    /// How long the bot has had the disc in hand (s).
    pub held_for: f32,
    pub others: &'a [Seen],
}

/// World ↔ the player's own side (the same turn both ways).
pub fn canon(v: [f32; 3], orange: bool) -> [f32; 3] {
    if orange { [-v[0], v[1], -v[2]] } else { v }
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

/// The network's input, as `dataset.py` builds it.
pub fn features(s: &Situation) -> [f32; FEATURES] {
    let o = s.orange;
    let mut x = [0.0f32; FEATURES];
    let me = canon(s.pos, o);
    let put = |x: &mut [f32; FEATURES], at: usize, v: [f32; 3], k: f32| {
        for i in 0..3 {
            x[at + i] = v[i] / k;
        }
    };
    put(&mut x, 0, me, POS);
    put(&mut x, 3, canon(s.vel, o), VEL);
    let dp = sub(canon(s.disc, o), me);
    put(&mut x, 6, dp, POS);
    put(&mut x, 9, canon(s.disc_vel, o), VEL);
    x[12] = (dp[0] * dp[0] + dp[1] * dp[1] + dp[2] * dp[2]).sqrt() / POS;
    x[13 + s.holder as usize] = 1.0;
    x[17 + usize::from(!s.start)] = 1.0;
    x[19] = (s.held_for / 3.0).min(1.0);
    let mut k = 20;
    for (mates, n) in [(true, MATES), (false, OPPS)] {
        let mut v: Vec<&Seen> = s.others.iter().filter(|p| p.mate == mates).collect();
        let d2 = |p: &Seen| {
            let d = sub(p.pos, s.pos);
            d[0] * d[0] + d[1] * d[1] + d[2] * d[2]
        };
        v.sort_by(|a, b| d2(a).total_cmp(&d2(b)));
        for p in v.iter().take(n) {
            put(&mut x, k, sub(canon(p.pos, o), me), POS);
            put(&mut x, k + 3, canon(p.vel, o), VEL);
            x[k + 6] = 1.0;
            x[k + 7] = if p.has_disc { 1.0 } else { 0.0 };
            k += 8;
        }
        k += 8 * n.saturating_sub(v.len());
    }
    for v in &mut x {
        *v = v.clamp(-8.0, 8.0);
    }
    x
}

// ── The network ────────────────────────────────────────────────────────────

struct Linear {
    rows: usize,
    cols: usize,
    w: Vec<f32>,
    b: Vec<f32>,
}

impl Linear {
    fn apply(&self, x: &[f32], out: &mut Vec<f32>) {
        out.clear();
        out.extend(self.b.iter().enumerate().map(|(r, b)| {
            let row = &self.w[r * self.cols..(r + 1) * self.cols];
            b + row.iter().zip(x).map(|(w, x)| w * x).sum::<f32>()
        }));
        debug_assert_eq!(out.len(), self.rows);
    }
}

struct Norm {
    g: Vec<f32>,
    b: Vec<f32>,
}

impl Norm {
    fn apply(&self, x: &mut [f32]) {
        let n = x.len() as f32;
        let mean = x.iter().sum::<f32>() / n;
        let var = x.iter().map(|v| (v - mean) * (v - mean)).sum::<f32>() / n;
        let inv = 1.0 / (var + 1e-5).sqrt();
        for (i, v) in x.iter_mut().enumerate() {
            *v = (*v - mean) * inv * self.g[i] + self.b[i];
        }
    }
}

fn gelu(x: f32) -> f32 {
    0.5 * x * (1.0 + (0.797_884_6 * (x + 0.044_715 * x * x * x)).tanh())
}

pub struct Model {
    trunk: Vec<(Linear, Norm)>,
    head_move: Linear,
    head_rel: Linear,
    head_relv: Linear,
    pub k_move: usize,
    pub k_rel: usize,
    pub move_scale: f32,
    pub rel_scale: f32,
}

/// One mixture: weights (softmax), means and spreads, `d` numbers each.
pub struct Mixture {
    pub p: Vec<f32>,
    pub mean: Vec<Vec<f32>>,
    pub std: Vec<Vec<f32>>,
}

impl Mixture {
    fn of(out: &[f32], k: usize, d: usize, scale: f32) -> Mixture {
        let logit = &out[..k];
        let top = logit.iter().cloned().fold(f32::MIN, f32::max);
        let e: Vec<f32> = logit.iter().map(|l| (l - top).exp()).collect();
        let s: f32 = e.iter().sum();
        let mean = (0..k).map(|i| out[k + i * d..k + (i + 1) * d].iter().map(|m| m * scale).collect()).collect();
        let std = (0..k).map(|i| out[k + k * d + i * d..k + k * d + (i + 1) * d].iter().map(|l| l.clamp(-5.0, 2.0).exp() * scale).collect()).collect();
        Mixture { p: e.iter().map(|v| v / s).collect(), mean, std }
    }

    /// A choice drawn by weight (`u` uniform in 0..1).
    pub fn draw(&self, u: f32) -> usize {
        let mut acc = 0.0;
        for (i, p) in self.p.iter().enumerate() {
            acc += p;
            if u < acc {
                return i;
            }
        }
        self.p.len() - 1
    }

    pub fn best(&self) -> usize {
        (0..self.p.len()).max_by(|a, b| self.p[*a].total_cmp(&self.p[*b])).unwrap_or(0)
    }
}

/// What the model says about one situation (the player's own side).
pub struct Out {
    /// Where to be after 0.5 s (0..3) and 1.0 s (3..6), from here (m).
    pub moves: Mixture,
    /// Holding the disc: the chance of letting go within 0.3 s.
    pub release: f32,
    /// The throw's velocity (m/s).
    pub throw: Mixture,
}

fn read_u32(d: &[u8], at: &mut usize) -> Option<u32> {
    let v = u32::from_le_bytes(d.get(*at..*at + 4)?.try_into().ok()?);
    *at += 4;
    Some(v)
}

fn read_f32s(d: &[u8], at: &mut usize, n: usize) -> Option<Vec<f32>> {
    let b = d.get(*at..*at + 4 * n)?;
    *at += 4 * n;
    Some(b.chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().expect("4 bytes"))).collect())
}

fn read_linear(d: &[u8], at: &mut usize) -> Option<Linear> {
    let rows = read_u32(d, at)? as usize;
    let cols = read_u32(d, at)? as usize;
    let w = read_f32s(d, at, rows * cols)?;
    let b = read_f32s(d, at, rows)?;
    Some(Linear { rows, cols, w, b })
}

impl Model {
    /// `bot_model.bin` as `train.py` writes it.
    pub fn parse(d: &[u8]) -> Option<Model> {
        if d.get(0..4)? != b"EBOT" {
            return None;
        }
        let mut at = 4;
        let version = read_u32(d, &mut at)?;
        let n_in = read_u32(d, &mut at)? as usize;
        let _width = read_u32(d, &mut at)?;
        let k_move = read_u32(d, &mut at)? as usize;
        let k_rel = read_u32(d, &mut at)? as usize;
        let _ = read_u32(d, &mut at)?;
        let scales = read_f32s(d, &mut at, 2)?;
        if version != 1 || n_in != FEATURES {
            return None;
        }
        let mut trunk = Vec::new();
        for _ in 0..3 {
            let l = read_linear(d, &mut at)?;
            let n = read_u32(d, &mut at)? as usize;
            let g = read_f32s(d, &mut at, n)?;
            let b = read_f32s(d, &mut at, n)?;
            trunk.push((l, Norm { g, b }));
        }
        let head_move = read_linear(d, &mut at)?;
        let head_rel = read_linear(d, &mut at)?;
        let head_relv = read_linear(d, &mut at)?;
        (at == d.len() && head_move.rows == k_move * 13 && head_relv.rows == k_rel * 7).then_some(Model {
            trunk,
            head_move,
            head_rel,
            head_relv,
            k_move,
            k_rel,
            move_scale: scales[0],
            rel_scale: scales[1],
        })
    }

    /// The shipped model.
    pub fn get() -> &'static Model {
        static M: OnceLock<Model> = OnceLock::new();
        M.get_or_init(|| Model::parse(include_bytes!("data/bot_model.bin")).expect("data/bot_model.bin is train.py's"))
    }

    /// The raw head outputs (move, release logit, throw), as torch gives them.
    fn raw(&self, x: &[f32]) -> (Vec<f32>, f32, Vec<f32>) {
        let mut h = x.to_vec();
        let mut t = Vec::new();
        for (l, n) in &self.trunk {
            l.apply(&h, &mut t);
            n.apply(&mut t);
            for v in &mut t {
                *v = gelu(*v);
            }
            std::mem::swap(&mut h, &mut t);
        }
        let mut m = Vec::new();
        let mut r = Vec::new();
        let mut v = Vec::new();
        self.head_move.apply(&h, &mut m);
        self.head_rel.apply(&h, &mut r);
        self.head_relv.apply(&h, &mut v);
        (m, r[0], v)
    }

    pub fn run(&self, x: &[f32; FEATURES]) -> Out {
        let (m, r, v) = self.raw(x);
        Out {
            moves: Mixture::of(&m, self.k_move, 6, self.move_scale),
            release: 1.0 / (1.0 + (-r).exp()),
            throw: Mixture::of(&v, self.k_rel, 3, self.rel_scale),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The network gives what torch gave for the same inputs
    /// (`data/bot_model_vectors.txt`: input line, then outputs line).
    #[test]
    fn the_network_matches_the_trainer() {
        let m = Model::get();
        let lines: Vec<Vec<f32>> = include_str!("data/bot_model_vectors.txt")
            .lines()
            .map(|l| l.split_whitespace().map(|v| v.parse().expect("a number")).collect())
            .collect();
        assert!(lines.len() >= 2);
        for pair in lines.chunks(2) {
            let (mo, r, v) = m.raw(&pair[0]);
            let got: Vec<f32> = mo.into_iter().chain([r]).chain(v).collect();
            assert_eq!(got.len(), pair[1].len());
            for (g, w) in got.iter().zip(&pair[1]) {
                assert!((g - w).abs() < 2e-3 + 1e-3 * w.abs(), "{g} vs {w}");
            }
        }
    }

    #[test]
    fn orange_sees_the_arena_turned() {
        let others = [Seen { pos: [1.0, 0.0, 10.0], vel: [0.0; 3], mate: true, has_disc: false }];
        let blue = Situation { orange: false, pos: [2.0, 1.0, -20.0], vel: [0.0, 0.0, 3.0], disc: [0.0; 3], disc_vel: [0.0; 3], holder: Holder::Free, start: false, held_for: 0.0, others: &others };
        let others_o = [Seen { pos: [-1.0, 0.0, -10.0], ..others[0] }];
        let orange = Situation { orange: true, pos: [-2.0, 1.0, 20.0], vel: [0.0, 0.0, -3.0], others: &others_o, ..blue };
        assert_eq!(features(&blue), features(&orange));
        let x = features(&blue);
        assert_eq!(x[13], 1.0);
        assert_eq!(x[18], 1.0);
        assert_eq!(x[26], 1.0); // the mate is seen
        assert_eq!(x[20 + 8 * MATES + 6], 0.0); // no opponents
    }
}

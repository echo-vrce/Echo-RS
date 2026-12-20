//! The bots' bodies and hands: real players' movement, played back.
//!
//! `data/bot_pose.bin` (`tools/bot_data/build_pose.py`) is 2 s clips of real
//! players from arena recordings, cut around throws, catches and plain
//! play, each frame relative to where the head faces. A bot plays one clip
//! at a time, the one whose frame best matches what the bot is doing (its
//! speed, where it is about to go, the disc in hand or near, a throw or
//! catch coming), and moves to a better one with a short crossfade. This is
//! motion matching, the way games animate characters from captured motion.
//!
//! Poses (`[f32; 22]`): head rotation, body basis, left and right hand
//! rotations (quaternions `x y z w`, yaw taken out), then the left and right
//! hand offsets from the head (m). The game's head frame: +z forward, +y up,
//! +x the player's left.

use std::sync::OnceLock;

pub const POSE: usize = 22;
pub const KEY: usize = 19;
const RATE: f32 = 30.0;
/// How often a bot looks for a better clip (s).
const SEARCH_EVERY: f32 = 0.33;
/// The crossfade to a new clip (s).
const BLEND: f32 = 0.3;

/// How much each part of the key counts in a match.
const WEIGHTS: [f32; KEY] = [
    1.0, 1.0, 1.0, // velocity
    1.5, 1.5, 1.5, // velocity 0.3 s on
    4.0, // holding the disc
    1.2, 1.2, 1.2, // the disc, near
    4.0, // a throw coming
    3.0, // a catch coming
    0.6, 0.6, 0.6, 0.6, 0.6, 0.6, // the hands now (smooth changes)
    0.5, // turning
];

pub struct Library {
    n: usize,
    /// Frames in a clip (clips lie end to end).
    clip: usize,
    pose: Vec<[f32; POSE]>,
    key: Vec<[f32; KEY]>,
    flags: Vec<u8>,
    /// Frames from each frame to its clip's next throw (`NO_THROW`: none).
    throw_after: Vec<u8>,
}

const NO_THROW: u8 = u8::MAX;
/// A throw decided: the clips that throw within this many frames (0.8 s).
const THROW_WITHIN: u8 = 24;

pub const CAN_START: u8 = 1;

/// How far a rotation (x, y, z, w) keeps up pointing up: 1 upright, -1 over.
fn up_y(q: &[f32]) -> f32 {
    1.0 - 2.0 * (q[0] * q[0] + q[2] * q[2])
}
pub const THROWN: u8 = 2;
pub const CAUGHT: u8 = 4;

impl Library {
    pub fn parse(d: &[u8]) -> Option<Library> {
        if d.get(0..4)? != b"EPOS" {
            return None;
        }
        let u = |i: usize| -> Option<u32> { Some(u32::from_le_bytes(d.get(4 + 4 * i..8 + 4 * i)?.try_into().ok()?)) };
        let (version, n, np, nk, clip) = (u(0)?, u(1)? as usize, u(2)? as usize, u(3)? as usize, u(4)? as usize);
        if version != 1 || np != POSE || nk != KEY || clip == 0 || n % clip != 0 {
            return None;
        }
        let mut at = 24;
        let f32s = |at: &mut usize, k: usize| -> Option<Vec<f32>> {
            let b = d.get(*at..*at + 4 * k)?;
            *at += 4 * k;
            Some(b.chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().expect("4"))).collect())
        };
        let ps = f32s(&mut at, POSE)?;
        let ks = f32s(&mut at, KEY)?;
        let i16s = |at: &mut usize, k: usize| -> Option<Vec<i16>> {
            let b = d.get(*at..*at + 2 * k)?;
            *at += 2 * k;
            Some(b.chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect())
        };
        let pq = i16s(&mut at, n * POSE)?;
        let kq = i16s(&mut at, n * KEY)?;
        let flags = d.get(at..at + n)?.to_vec();
        if at + n != d.len() {
            return None;
        }
        let pose: Vec<[f32; POSE]> = (0..n).map(|i| std::array::from_fn(|c| f32::from(pq[i * POSE + c]) / ps[c])).collect();
        let key = (0..n).map(|i| std::array::from_fn(|c| f32::from(kq[i * KEY + c]) / ks[c])).collect();
        let mut flags = flags;
        // Real players turn over in zero g (8% of clips); a bot playing one
        // looks thrown upside down. No clip with a head or body tipped past
        // 55° may start.
        for c in 0..n / clip {
            let tipped = (c * clip..(c + 1) * clip).any(|i| up_y(&pose[i][0..4]) < 0.57 || up_y(&pose[i][4..8]) < 0.57);
            if tipped {
                for f in &mut flags[c * clip..(c + 1) * clip] {
                    *f &= !CAN_START;
                }
            }
        }
        let mut throw_after = vec![NO_THROW; n];
        for c in 0..n / clip {
            let mut next = NO_THROW;
            for i in (c * clip..(c + 1) * clip).rev() {
                if flags[i] & THROWN != 0 {
                    next = 0;
                } else if next != NO_THROW {
                    next = next.saturating_add(1).min(NO_THROW - 1);
                }
                throw_after[i] = next;
            }
        }
        Some(Library { n, clip, pose, key, flags, throw_after })
    }

    pub fn get() -> &'static Library {
        static L: OnceLock<Library> = OnceLock::new();
        L.get_or_init(|| Library::parse(include_bytes!("data/bot_pose.bin")).expect("data/bot_pose.bin is build_pose.py's"))
    }

    pub fn len(&self) -> usize {
        self.n
    }

    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    fn cost(&self, i: usize, q: &[f32; KEY]) -> f32 {
        let k = &self.key[i];
        (0..KEY).map(|c| WEIGHTS[c] * (k[c] - q[c]) * (k[c] - q[c])).sum()
    }

    /// The frame that best matches `q`, of those a clip may start at.
    fn best(&self, q: &[f32; KEY]) -> Option<(usize, f32)> {
        (0..self.n)
            .filter(|&i| self.flags[i] & CAN_START != 0)
            .map(|i| (i, self.cost(i, q)))
            .min_by(|a, b| a.1.total_cmp(&b.1))
    }

    /// The best frame to throw from: one whose clip throws soon.
    fn best_throw(&self, q: &[f32; KEY]) -> Option<(usize, f32)> {
        (0..self.n)
            .filter(|&i| self.flags[i] & CAN_START != 0 && self.throw_after[i] >= 4 && self.throw_after[i] <= THROW_WITHIN)
            .map(|i| (i, self.cost(i, q)))
            .min_by(|a, b| a.1.total_cmp(&b.1))
    }

    /// The pose at a fractional frame (between two frames of one clip).
    fn at(&self, t: f32) -> [f32; POSE] {
        let i = (t.floor() as usize).min(self.n - 1);
        let j = (i + 1).min(self.n - 1);
        mix(&self.pose[i], &self.pose[j], t - i as f32)
    }

    pub fn flags(&self, t: f32) -> u8 {
        self.flags[(t.floor() as usize).min(self.n - 1)]
    }
}

fn nlerp(a: &[f32], b: &[f32], t: f32, out: &mut [f32]) {
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let s = if dot < 0.0 { -1.0 } else { 1.0 };
    for i in 0..4 {
        out[i] = a[i] * (1.0 - t) + s * b[i] * t;
    }
    let n = out.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-6);
    for v in out.iter_mut() {
        *v /= n;
    }
}

/// Two poses blended: rotations by nlerp, offsets linearly.
pub fn mix(a: &[f32; POSE], b: &[f32; POSE], t: f32) -> [f32; POSE] {
    let mut o = [0.0; POSE];
    for q in 0..4 {
        nlerp(&a[q * 4..q * 4 + 4], &b[q * 4..q * 4 + 4], t, &mut o[q * 4..q * 4 + 4]);
    }
    for i in 16..POSE {
        o[i] = a[i] + (b[i] - a[i]) * t;
    }
    o
}

/// What the bot is doing, for the match (`build_pose.py`'s key; all in the
/// head's yaw frame).
pub struct Query {
    pub vel: [f32; 3],
    pub vel_soon: [f32; 3],
    pub holding: bool,
    /// The disc from the head (m).
    pub disc: [f32; 3],
    /// s until the bot throws (it wants to), if it does soon.
    pub throw_in: Option<f32>,
    /// s until it expects to catch the disc.
    pub catch_in: Option<f32>,
    pub yaw_rate: f32,
}

const SOON: f32 = 0.5;

impl Query {
    fn key(&self, hands: &[f32]) -> [f32; KEY] {
        let mut k = [0.0; KEY];
        for i in 0..3 {
            k[i] = self.vel[i] / 5.0;
            k[3 + i] = self.vel_soon[i] / 5.0;
        }
        k[6] = if self.holding { 1.0 } else { 0.0 };
        let d = self.disc.map(|v| v / 3.0);
        let n = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
        for i in 0..3 {
            k[7 + i] = if n > 1.0 { d[i] / n } else { d[i] };
        }
        let soon = |t: Option<f32>| t.filter(|t| *t <= SOON).map_or(0.0, |t| 1.0 - t.max(0.0) / SOON);
        k[10] = soon(self.throw_in);
        k[11] = soon(self.catch_in);
        k[12..18].copy_from_slice(hands);
        k[18] = self.yaw_rate / 5.0;
        k
    }
}

/// One bot's playback.
pub struct Player {
    /// The frame playing (fractional).
    t: f32,
    since_search: f32,
    /// The pose blending out, and how far the blend is.
    from: Option<([f32; POSE], f32)>,
    last: [f32; POSE],
}

/// This frame's pose, and whether the clip let go of the disc or caught it
/// since the last frame.
pub struct Frame {
    pub pose: [f32; POSE],
    pub thrown: bool,
    pub caught: bool,
    /// The hand the clip holds the disc in: 1 left, 2 right (0 none).
    pub hand: u8,
}

impl Player {
    pub fn new(lib: &Library) -> Player {
        let t = lib.best(&[0.0; KEY]).map_or(0.0, |(i, _)| i as f32);
        Player { t, since_search: SEARCH_EVERY, from: None, last: lib.at(t) }
    }

    /// On by `dt`, matching `q`. `force` looks for a new clip now (a throw
    /// was just decided).
    pub fn step(&mut self, lib: &Library, q: &Query, dt: f32, force: bool) -> Frame {
        let before = self.t;
        self.t += dt * RATE;
        let i = self.t.floor() as usize;
        // At this clip's last frame (the next is another clip), or time to
        // look again.
        let ended = i + 1 >= lib.n || (i + 1) % lib.clip == 0 || i / lib.clip != before.floor() as usize / lib.clip;
        self.since_search += dt;
        let mut thrown = false;
        let mut caught = false;
        for f in (before.floor() as usize + 1)..=i.min(lib.n - 1) {
            thrown |= lib.flags[f] & THROWN != 0;
            caught |= lib.flags[f] & CAUGHT != 0;
        }
        // A throw decided and this clip's throw still ahead: play it out.
        let clip_end = ((i / lib.clip) + 1) * lib.clip;
        let throw_ahead = q.throw_in.is_some() && (i..clip_end.min(lib.n)).any(|f| lib.flags[f] & THROWN != 0);
        if ended || force || (self.since_search >= SEARCH_EVERY && !throw_ahead) {
            self.since_search = 0.0;
            let key = q.key(&self.last[16..22]);
            let now = lib.cost(i.min(lib.n - 1), &key);
            // A throw just decided: a clip that throws, not the closest one.
            let found = if force && q.throw_in.is_some() { lib.best_throw(&key).or_else(|| lib.best(&key)) } else { lib.best(&key) };
            if let Some((b, c)) = found {
                // Jump only for a clearly better match (or when it must).
                let near = (b as f32 - self.t).abs() < 6.0;
                if ended || force || (!near && c < now * 0.6) {
                    self.from = Some((self.last, 0.0));
                    self.t = b as f32;
                }
            }
        }
        let mut pose = lib.at(self.t);
        if let Some((p, k)) = self.from {
            let k = k + dt / BLEND;
            if k >= 1.0 {
                self.from = None;
            } else {
                pose = mix(&p, &pose, k);
                self.from = Some((p, k));
            }
        }
        self.last = pose;
        let hand = (lib.flags(self.t) >> 3) & 3;
        Frame { pose, thrown, caught, hand }
    }
}

/// `v` in the head's yaw frame turned out to the world (yaw 0 faces +z).
pub fn to_world(v: [f32; 3], yaw: f32) -> [f32; 3] {
    let (s, c) = yaw.sin_cos();
    [v[0] * c + v[2] * s, v[1], -v[0] * s + v[2] * c]
}

/// A world vector into the head's yaw frame.
pub fn to_head(v: [f32; 3], yaw: f32) -> [f32; 3] {
    to_world(v, -yaw)
}

/// A yaw-frame rotation turned out to the world.
pub fn rot_world(q: &[f32], yaw: f32) -> [f32; 4] {
    let (s, c) = (yaw / 2.0).sin_cos();
    // (0, s, 0, c) * q
    let (x, y, z, w) = (q[0], q[1], q[2], q[3]);
    [c * x + s * z, c * y + s * w, c * z - s * x, c * w - s * y]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_library_reads() {
        let lib = Library::get();
        assert!(lib.len() > 1000);
        // Rotations are unit length.
        for p in lib.pose.iter().step_by(97) {
            for q in 0..4 {
                let n: f32 = p[q * 4..q * 4 + 4].iter().map(|v| v * v).sum();
                assert!((n - 1.0).abs() < 0.01, "{n}");
            }
        }
        assert!(lib.flags.iter().any(|f| f & THROWN != 0));
    }

    #[test]
    fn a_throw_plays_a_throw() {
        let lib = Library::get();
        let mut p = Player::new(lib);
        let mut q = Query { vel: [0.0, 0.0, 3.0], vel_soon: [0.0, 0.0, 3.0], holding: true, disc: [0.2, -0.3, 0.3], throw_in: None, catch_in: None, yaw_rate: 0.0 };
        for _ in 0..50 {
            p.step(lib, &q, 1.0 / 72.0, false);
        }
        // Decide to throw in 0.3 s: the clip lets go within about 0.6 s.
        let mut left = 0.3;
        let mut thrown_at = None;
        for n in 0..72 {
            q.throw_in = Some(left);
            left -= 1.0 / 72.0;
            if p.step(lib, &q, 1.0 / 72.0, n == 0).thrown {
                thrown_at = Some(n);
                break;
            }
        }
        let n = thrown_at.expect("the clip throws");
        assert!(n < 48, "thrown after {n} frames");
    }

    #[test]
    fn yaw_turns_both_ways() {
        let v = [0.3, -0.5, 0.2];
        let w = to_world(v, 1.1);
        let back = to_head(w, 1.1);
        for i in 0..3 {
            assert!((back[i] - v[i]).abs() < 1e-5);
        }
        // Facing yaw 90°: forward +z of the head is world +x.
        let f = to_world([0.0, 0.0, 1.0], std::f32::consts::FRAC_PI_2);
        assert!((f[0] - 1.0).abs() < 1e-5);
        let q = rot_world(&[0.0, 0.0, 0.0, 1.0], 0.7);
        assert!((q[1] - (0.35f32).sin()).abs() < 1e-5);
    }
}

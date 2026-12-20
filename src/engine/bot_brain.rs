//! The arena bots' brain: what a bot does each frame, from what it sees.
//!
//! Compiled into the server and, as the same file, into `bot_brain/` (a
//! DLL the server can swap in while it runs: `--bot-brain <dll>`). Between
//! the two only C types pass (`WorldC`, `Init`, `Out`, `Api`), so a brain
//! built at another time still fits the server, and a swap carries each
//! bot on from where it was (its place, speed, heading, launch).
//!
//! Skill: the game's own table, `mp_arena_ai_difficulty.json`. Play: the
//! move and throw network learned from arena recordings (`bot_model`), and
//! real players' bodies and hands (`bot_pose`).

#![allow(clippy::missing_safety_doc)]

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use super::bot_model::{self, Holder, Seen, Situation};
use super::bot_pose;

/// Bumped when the C types change: a brain of another version is refused.
pub const API_VERSION: u32 = 3;

// ── The game's skill table ──────────────────────────────────────────────────

/// The game's levels, easiest first (the table's own names).
pub const LEVELS: [&str; 7] = ["very_easy", "easy", "easy_medium", "medium", "medium_hard", "hard", "very_hard"];

/// The level public matches' bots play at unless the host says otherwise.
pub const DEFAULT_LEVEL: &str = "medium";

pub fn table() -> &'static HashMap<String, HashMap<String, f32>> {
    static T: OnceLock<HashMap<String, HashMap<String, f32>>> = OnceLock::new();
    T.get_or_init(|| {
        let v: serde_json::Value = serde_json::from_str(&lenient_json(include_str!("data/mp_arena_ai_difficulty.json"))).expect("the bundled skill table parses");
        let mut out = HashMap::new();
        for name in LEVELS {
            let vals = v.get(name).and_then(|o| o.as_object()).map(|o| o.iter().filter_map(|(k, x)| Some((k.to_ascii_lowercase(), x.as_f64()? as f32))).collect()).unwrap_or_default();
            out.insert(name.to_string(), vals);
        }
        out
    })
}

/// The game's JSON files have `//` comments and trailing commas.
fn lenient_json(s: &str) -> String {
    let no_comments: String = s.lines().map(|l| l.split("//").next().unwrap_or("")).collect::<Vec<_>>().join("\n");
    let c: Vec<char> = no_comments.chars().collect();
    let mut out = String::with_capacity(c.len());
    for (i, &ch) in c.iter().enumerate() {
        if ch == ',' && c[i + 1..].iter().find(|x| !x.is_whitespace()).is_some_and(|x| *x == '}' || *x == ']') {
            continue;
        }
        out.push(ch);
    }
    out
}

/// One level's values, as the brain uses them.
#[derive(Clone, Copy, Debug)]
pub struct Skill {
    pub shot_accuracy: f32,
    pub dunk_prob: f32,
    pub regrab_delay: f32,
    pub pass_accuracy: f32,
    pub pass_offset: f32,
    pub min_throw: f32,
    pub max_throw: f32,
    pub min_pass: f32,
    pub max_pass: f32,
    pub min_hold: f32,
    pub steal_prob: f32,
    pub reach: f32,
    pub goalie_catch: (f32, f32),
    pub goalie_reaction: f32,
    pub push_off: f32,
    pub boost_cooldown: f32,
    pub max_speed: f32,
    pub get_disc_delay: f32,
    pub miss_first_shot: bool,
    pub disc_pred: f32,
    pub brake_pause: (f32, f32),
    pub prefer_pass: f32,
}

impl Skill {
    pub fn of(level: &str) -> Skill {
        let t = table().get(level).or_else(|| table().get(DEFAULT_LEVEL)).expect("the default level is in the table");
        let g = |k: &str, d: f32| t.get(k).copied().unwrap_or(d);
        Skill {
            shot_accuracy: g("shotaccuracy", 0.7),
            dunk_prob: g("dunkshotprobability", 0.5),
            regrab_delay: g("regrabdelay", 1.0),
            pass_accuracy: g("passaccuracy", 0.75),
            pass_offset: g("passoffset", 5.0),
            min_throw: g("minthrowspeed", 6.0),
            max_throw: g("maxthrowspeed", 10.0),
            min_pass: g("minpassspeed", 5.0),
            max_pass: g("maxpassspeed", 10.0),
            min_hold: g("minholdtime", 1.0),
            steal_prob: g("stealdiscprob", 1.0),
            reach: g("catcharmreach", 0.65) + g("catchhandradius", 0.25) + g("catchtwitchrange", 0.15).min(1.0),
            goalie_catch: (g("mingoaliecatchchance", 0.15), g("maxgoaliecatchchance", 1.0)),
            goalie_reaction: g("maxgoaliecatchreactiontime", 0.5),
            push_off: g("pathingpushoffspeed", 4.0),
            boost_cooldown: g("pathingboostcooldown", 8.0),
            max_speed: g("maxspeed", 1000.0),
            get_disc_delay: g("ttgtogetdisc", 1.0),
            miss_first_shot: g("missfirstshot", 0.0) >= 0.5,
            disc_pred: g("discpredmult", 1.5),
            brake_pause: (g("brakepausetimemin", 0.0), g("brakepausetimemax", 0.0)),
            prefer_pass: g("preferpasstoplayer", 1.0),
        }
    }
}

// ── Between server and brain (C types only) ───────────────────────────────

/// A player on a team, as the bots see them.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct OtherC {
    pub slot: u16,
    pub team: u8,
    pub pos: [f32; 3],
    pub vel: [f32; 3],
}

/// The arena this frame, for one bot.
#[repr(C)]
pub struct WorldC {
    /// Seconds on the server's clock.
    pub t: f64,
    /// The bot's own slot and team, and its level (index in `LEVELS`).
    pub slot: u16,
    pub team: u8,
    pub level: u8,
    /// The map (`walls::solid`).
    pub map: u64,
    pub play: u8,
    pub launch: u8,
    pub disc: [f32; 3],
    pub disc_vel: [f32; 3],
    /// The disc's holder by the server's grant (-1: nobody), its handle as
    /// grabs name it, the holder's team (-1), and whether it is in hand.
    pub holder: i32,
    pub holder_handle: u32,
    pub holder_team: i32,
    pub in_hand: u8,
    /// Granted to this slot and not let go (-1: no grant).
    pub granted: i32,
    /// 0 waiting for players, 1 match countdown, 2 round start, 3 play,
    /// 4 goal, 5 over; seconds in it.
    pub phase: u8,
    pub phase_t: f32,
    /// The server has the disc (between points, or the joust at centre).
    pub server_disc: u8,
    pub players: *const OtherC,
    pub n_players: usize,
}

/// Where a new brain takes a bot on from.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Init {
    pub team: u8,
    pub launched: u8,
    pub head: [f32; 3],
    pub vel: [f32; 3],
    pub yaw: f32,
    pub shots: u32,
}

/// The bot this frame: its body, hands, the disc it has, and its ask.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Out {
    pub head: [f32; 3],
    pub vel: [f32; 3],
    pub yaw: f32,
    pub head_ori: [f32; 4],
    pub basis: [f32; 4],
    pub lq: [f32; 4],
    pub rq: [f32; 4],
    /// The hands from the head, in the world.
    pub l_off: [f32; 3],
    pub r_off: [f32; 3],
    /// 0 none, 1 in the bot's hand, 2 thrown by it (in flight).
    pub disc: u8,
    pub disc_pos: [f32; 3],
    pub disc_vel: [f32; 3],
    /// 0 nothing, 1 grab (from `believed`), 2 let go.
    pub touch: u8,
    pub believed: u32,
    pub launched: u8,
    pub shots: u32,
    /// What it is doing, for the log (UTF-8, zero padded).
    pub doing: [u8; 32],
}

impl Default for Out {
    fn default() -> Out {
        Out { head: [0.0; 3], vel: [0.0; 3], yaw: 0.0, head_ori: [0.0, 0.0, 0.0, 1.0], basis: [0.0, 0.0, 0.0, 1.0], lq: [0.0, 0.0, 0.0, 1.0], rq: [0.0, 0.0, 0.0, 1.0], l_off: [0.0; 3], r_off: [0.0; 3], disc: 0, disc_pos: [0.0; 3], disc_vel: [0.0; 3], touch: 0, believed: 0, launched: 0, shots: 0, doing: [0; 32] }
    }
}

impl Out {
    pub fn doing(&self) -> &str {
        let n = self.doing.iter().position(|b| *b == 0).unwrap_or(32);
        std::str::from_utf8(&self.doing[..n]).unwrap_or("?")
    }
}

/// A brain's entry points.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Api {
    pub version: u32,
    pub new: unsafe extern "C" fn(*const Init) -> *mut c_void,
    pub free: unsafe extern "C" fn(*mut c_void),
    pub step: unsafe extern "C" fn(*mut c_void, *const WorldC, *mut Out),
}

unsafe extern "C" fn api_new(init: *const Init) -> *mut c_void {
    let init = unsafe { *init };
    Box::into_raw(Box::new(Brain::new(init))) as *mut c_void
}

unsafe extern "C" fn api_free(b: *mut c_void) {
    if !b.is_null() {
        drop(unsafe { Box::from_raw(b as *mut Brain) });
    }
}

unsafe extern "C" fn api_step(b: *mut c_void, w: *const WorldC, out: *mut Out) {
    let (b, w) = unsafe { (&mut *(b as *mut Brain), &*w) };
    let players = if w.players.is_null() || w.n_players == 0 { &[][..] } else { unsafe { std::slice::from_raw_parts(w.players, w.n_players) } };
    // A brain that panics leaves its bot still for the frame, not the server down.
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| b.step(w, players)));
    unsafe { *out = r.unwrap_or(b.last) };
}

/// This brain's entry points (the DLL exports them as `ers_bot_brain`).
pub fn api() -> Api {
    Api { version: API_VERSION, new: api_new, free: api_free, step: api_step }
}

// ── The brain ───────────────────────────────────────────────────────────────

/// What the bot asks of the server this frame.
#[derive(Debug, PartialEq, Clone, Copy)]
enum Touch {
    Grab { believed: u32 },
    Release,
}

/// The arena as the brain reads it this frame.
struct World<'a> {
    play: bool,
    launch: bool,
    disc: [f32; 3],
    disc_vel: [f32; 3],
    holder: Option<u16>,
    holder_handle: u32,
    holder_team: Option<u8>,
    in_hand: bool,
    granted: Option<u16>,
    phase: u8,
    phase_t: f32,
    server_disc: bool,
    players: &'a [OtherC],
    /// What bodies hit, and what the disc hits (it flies through some).
    walls: Option<&'static super::walls::Walls>,
    grip_walls: Option<&'static super::walls::Walls>,
    disc_walls: Option<&'static super::walls::Walls>,
    map: u64,
}

pub struct Brain {
    team: u8,
    slot: u16,
    level: u8,
    skill: Skill,
    /// The server's clock against this brain's (made when it first steps).
    clock: Option<(f64, Instant)>,
    last_t: f64,
    head: [f32; 3],
    vel: [f32; 3],
    yaw: f32,
    yaw_rate: f32,
    /// Real players' movement, playing.
    anim: bot_pose::Player,
    pose: [f32; bot_pose::POSE],
    /// The disc's hand in the clip: 1 left, 2 right.
    hand: u8,
    /// The model's plan: decided when, the mixture choice, and where to be
    /// 0.5 s on (world).
    plan: Option<Plan>,
    next_decide: Instant,
    held_since: Option<Instant>,
    /// A throw decided: its velocity, and the latest it leaves the hand.
    throw: Option<([f32; 3], Instant)>,
    throw_new: bool,
    /// A throw in flight, simulated here (the thrower's game does in native).
    flight: Option<([f32; 3], [f32; 3], Instant)>,
    asked_at: Option<Instant>,
    regrab_at: Instant,
    near_since: Option<Instant>,
    shots: u32,
    /// 0 in the room, 1 out in the arena, 2 in the tube.
    launched: u8,
    gripping: bool,
    grip_at: Instant,
    /// Put in its room (or carried on from a swap) on its first frame.
    placed: bool,
    /// Toward the surface or player a hand has (unit), and the push off it:
    /// until when it pushes, and when the next may start.
    /// Its part in the team's play.
    role: Role,
    grip_dir: [f32; 3],
    push_until: Instant,
    push_ready: Instant,
    /// An arm out for the disc: which hand (1 left, 2 right), how far out
    /// (0-1), and to where (world).
    reach: Option<(u8, f32, [f32; 3])>,
    /// The disc to close in on this frame (going for it).
    chase: Option<[f32; 3]>,
    /// The objective's target and since when (kept a while, not re-picked).
    target: Option<([f32; 3], Instant)>,
    doing: &'static str,
    last: Out,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Role {
    Carrier,
    Leader,
    Defender,
    Open,
}

#[derive(Clone, Copy)]
struct Plan {
    at: Instant,
    chosen: Instant,
    choice: usize,
    to: [f32; 3],
}

const DECIDE_EVERY: Duration = Duration::from_millis(100); // the model's own rate
const GOAL_Z: f32 = 36.0;
/// Real players' limits (arena recordings, 0.3 s windows): about the 95th
/// percentile of acceleration, and of head turning.
const ACCEL: f32 = 20.0;
const TURN: f32 = 8.0;
/// Hand thrusters: a player's slow way of moving, and how fast it goes.
const THRUST: f32 = 1.5;
const THRUST_TOP: f32 = 3.0;
/// The pace a player keeps between pushes (replays: median 4.35 m/s).
const CRUISE: f32 = 6.5;
/// Off a wall or a player: as fast as real players push (99%: 18 m/s
/// with regrabs; one push about 10).
const PUSH_TOP: f32 = 10.0;
/// A shove's acceleration (0.2 s of it: about 7 m/s a push).
const PUSH_ACCEL: f32 = 35.0;
/// The disc's carrier, as the game caps one.
const CARRY_TOP: f32 = 4.65;
/// A body's reach for a wall, and its size against one.
const GRIP_REACH: f32 = 1.1;
const BODY: f32 = 0.35;
/// Where a body is, below its head (m): head, torso, feet.
const BODY_POINTS: [f32; 3] = [0.0, 0.6, 1.1];
/// The farthest a carrier goes toward a tube (its shield at 40).
const CARRY_Z: f32 = 39.3;
const GRIP_DIRS: [[f32; 3]; 14] = [
    [1.0, 0.0, 0.0], [-1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, -1.0, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0, -1.0],
    [1.0, 1.0, 1.0], [1.0, 1.0, -1.0], [1.0, -1.0, 1.0], [1.0, -1.0, -1.0],
    [-1.0, 1.0, 1.0], [-1.0, 1.0, -1.0], [-1.0, -1.0, 1.0], [-1.0, -1.0, -1.0],
];
/// The launch tube's speed (arena recordings: 12 m/s out of it).
const TUBE_SPEED: f32 = 12.0;
/// Passes and shots as real players throw them (the skill table's are far slower).
const PASS_MIN: f32 = 9.0;
const PASS_MAX: f32 = 18.0;
const SHOT_MIN: f32 = 10.0;
/// A grab: the disc this close to a hand, as the game takes one.
const GRAB_REACH: f32 = 0.25;
/// How far a hand gets from the head.
const ARM: f32 = 0.8;

fn rnd() -> f32 {
    rand::random::<f32>()
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn add(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn scale(a: [f32; 3], s: f32) -> [f32; 3] {
    a.map(|x| x * s)
}

fn len(a: [f32; 3]) -> f32 {
    (a[0] * a[0] + a[1] * a[1] + a[2] * a[2]).sqrt()
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

fn norm(a: [f32; 3]) -> [f32; 3] {
    let l = len(a);
    if l < 1e-5 { [0.0; 3] } else { scale(a, 1.0 / l) }
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn jitter(r: f32) -> [f32; 3] {
    [r * (2.0 * rnd() - 1.0), r * (2.0 * rnd() - 1.0), r * (2.0 * rnd() - 1.0)]
}

fn wrap(a: f32) -> f32 {
    let tau = std::f32::consts::TAU;
    (a + std::f32::consts::PI).rem_euclid(tau) - std::f32::consts::PI
}

impl Brain {
    pub fn new(init: Init) -> Brain {
        let now = Instant::now();
        Brain {
            team: init.team,
            slot: 0,
            level: u8::MAX,
            skill: Skill::of(DEFAULT_LEVEL),
            clock: None,
            last_t: 0.0,
            head: init.head,
            vel: init.vel,
            yaw: init.yaw,
            yaw_rate: 0.0,
            anim: bot_pose::Player::new(bot_pose::Library::get()),
            pose: [0.0; bot_pose::POSE],
            hand: 2,
            plan: None,
            next_decide: now,
            held_since: None,
            throw: None,
            throw_new: false,
            flight: None,
            asked_at: None,
            regrab_at: now,
            near_since: None,
            shots: init.shots,
            launched: init.launched,
            gripping: false,
            grip_at: now,
            placed: false,
            role: Role::Open,
            grip_dir: [0.0; 3],
            push_until: now,
            push_ready: now,
            reach: None,
            chase: None,
            target: None,
            doing: "joining",
            last: Out { head: init.head, vel: init.vel, yaw: init.yaw, ..Out::default() },
        }
    }

    /// One frame: the bot's move, and what it asks of the server.
    pub fn step(&mut self, wc: &WorldC, players: &[OtherC]) -> Out {
        let now = match self.clock {
            Some((t0, i0)) => i0 + Duration::from_secs_f64((wc.t - t0).max(0.0)),
            None => {
                let i = Instant::now();
                self.clock = Some((wc.t, i));
                self.last_t = wc.t;
                i
            }
        };
        let dt = ((wc.t - self.last_t) as f32).clamp(0.001, 0.1);
        self.last_t = wc.t;
        if wc.level != self.level {
            self.level = wc.level;
            self.skill = Skill::of(LEVELS.get(usize::from(wc.level)).copied().unwrap_or(DEFAULT_LEVEL));
        }
        self.team = wc.team;
        self.slot = wc.slot;
        // A new bot, not yet out: in its team's room.
        if self.launched == 0 && !self.placed {
            self.head = self.room();
            self.vel = [0.0; 3];
        }
        self.placed = true;
        let w = World {
            play: wc.play != 0,
            launch: wc.launch != 0,
            disc: wc.disc,
            disc_vel: wc.disc_vel,
            holder: u16::try_from(wc.holder).ok(),
            holder_handle: wc.holder_handle,
            holder_team: u8::try_from(wc.holder_team).ok(),
            in_hand: wc.in_hand != 0,
            granted: u16::try_from(wc.granted).ok(),
            phase: wc.phase,
            phase_t: wc.phase_t,
            server_disc: wc.server_disc != 0,
            players,
            // Bodies: the solid level. The grab cubes and the strip along the
            // centre line have no body collision (real players fly through
            // them); hands still take hold of them.
            walls: super::walls::solid(wc.map),
            grip_walls: super::walls::of(wc.map),
            disc_walls: super::walls::solid(wc.map),
            map: wc.map,
        };
        let touch = self.tick(&w, wc.slot, dt, now);
        let flight = self.flight.map(|(p, v, _)| (p, v));
        let p = self.pose;
        let (l, r) = self.hand_offs();
        let mut out = Out {
            head: self.head,
            vel: self.vel,
            yaw: self.yaw,
            head_ori: bot_pose::rot_world(&p[0..4], self.yaw),
            basis: bot_pose::rot_world(&p[4..8], self.yaw),
            lq: bot_pose::rot_world(&p[8..12], self.yaw),
            rq: bot_pose::rot_world(&p[12..16], self.yaw),
            l_off: l,
            r_off: r,
            launched: self.launched,
            shots: self.shots,
            ..Out::default()
        };
        if self.held_since.is_some() && w.holder == Some(wc.slot) {
            out.disc = 1;
            // Never through a wall or the floor: a hand past one holds the
            // disc on the near side.
            let hand = self.hand_pos();
            out.disc_pos = match w.disc_walls.and_then(|wl| wl.first_hit(self.head, sub(hand, self.head))) {
                Some((t, _)) => add(self.head, scale(sub(hand, self.head), (t - 0.15 / len(sub(hand, self.head)).max(0.15)).max(0.0))),
                None => hand,
            };
            out.disc_vel = self.vel;
        } else if let Some((p, v)) = flight {
            out.disc = 2;
            out.disc_pos = p;
            out.disc_vel = v;
        }
        match touch {
            Some(Touch::Grab { believed }) => {
                out.touch = 1;
                out.believed = believed;
            }
            Some(Touch::Release) => out.touch = 2,
            None => {}
        }
        let d = self.doing.as_bytes();
        out.doing[..d.len().min(31)].copy_from_slice(&d[..d.len().min(31)]);
        self.last = out;
        self.last.touch = 0;
        out
    }

    /// +1: this team scores in the +z goal (blue); -1 orange.
    fn attack(&self) -> f32 {
        if self.team == 1 { -1.0 } else { 1.0 }
    }

    fn orange(&self) -> bool {
        self.team == 1
    }

    /// Where the bot waits for a round: its team's room behind its goal
    /// (the arena turns 180° from one team's end to the other's).
    fn room(&self) -> [f32; 3] {
        let a = self.attack();
        // The bot's spawn pod (five to a room, arena recordings: where real
        // players stand as a round's start begins), by its place on the team.
        const PODS: [[f32; 3]; 5] = [[0.0, -2.53, 77.5], [-2.5, -2.53, 76.5], [2.5, -2.53, 76.5], [-4.5, -2.54, 74.5], [4.5, -2.54, 74.5]];
        let p = PODS[usize::from(self.slot / 2) % PODS.len()];
        [a * p[0], p[1], -a * p[2]]
    }

    /// Where a player is `left` seconds before play in a round's start:
    /// real players' median way (arena recordings) from deep in the room
    /// up to the tube, a wait there, then into it as the doors open.
    fn round_start_at(&self, left: f32) -> [f32; 3] {
        // (s before play, |z|, y, x) for the top tube and for the right side
        // tube (the left is its mirror).
        const TOP: [(f32, f32, f32, f32); 10] = [
            (15.0, 72.1, -1.6, 0.0), (14.0, 68.2, -0.8, 0.0), (13.0, 63.4, 0.4, 0.0), (12.0, 59.5, 1.3, 0.0), (11.0, 56.1, 2.1, 0.0),
            (10.0, 54.0, 3.6, 0.0), (9.0, 53.6, 4.1, 0.0), (2.0, 53.6, 4.5, 0.0), (1.0, 51.9, 4.5, 0.0), (0.0, 47.8, 4.5, 0.0),
        ];
        const SIDE: [(f32, f32, f32, f32); 10] = [
            (15.0, 61.4, -1.15, 3.85), (14.0, 59.0, -0.5, 4.05), (13.0, 57.0, 0.17, 4.11), (12.0, 55.3, 0.75, 4.19), (11.0, 54.4, 0.97, 4.22),
            (10.0, 54.0, 1.09, 4.26), (9.0, 53.9, 1.21, 4.29), (2.0, 53.7, 1.44, 4.52), (1.0, 52.6, 1.47, 4.51), (0.0, 47.1, 1.46, 4.32),
        ];
        let tube = self.tube();
        let way = if tube == 0.0 { &TOP } else { &SIDE };
        let left = left.clamp(0.0, 15.0);
        // The first second: out of the pod onto the way.
        if left > 14.0 {
            let (pod, on) = (self.room(), self.round_start_at(14.0));
            return std::array::from_fn(|k| lerp(on[k], pod[k], left - 14.0));
        }
        let i = way.iter().position(|w| w.0 <= left).unwrap_or(way.len() - 1).max(1);
        let (hi, lo) = (way[i - 1], way[i]);
        let t = if hi.0 > lo.0 { (hi.0 - left) / (hi.0 - lo.0) } else { 1.0 };
        let a = self.attack();
        // Two to a tube: a little apart.
        let k = if self.team_index() < 2 { -0.3 } else { 0.3 };
        [a * (tube * lerp(hi.3, lo.3, t) + k), lerp(hi.2, lo.2, t), -a * lerp(hi.1, lo.1, t)]
    }

    /// The bot's place on its team (slots alternate teams).
    fn team_index(&self) -> usize {
        usize::from(self.slot / 2)
    }

    /// The tube it launches from: with the disc at centre for a launch, two
    /// to each side tube (+1 right, -1 left as the team faces), a fifth to
    /// the top (0).
    fn tube(&self) -> f32 {
        [1.0, -1.0, 1.0, -1.0, 0.0][self.team_index() % 5]
    }

    /// One frame of play: moves, and what to ask the server. Records for
    /// the link go on the bot's transport.
    fn tick(&mut self, w: &World, slot: u16, dt: f32, now: Instant) -> Option<Touch> {
        self.chase = None;
        let a = self.attack();
        // Granted to the bot and not thrown by it: in its hand. (The disc's
        // last record may still be the thrower's, "not in hand", until this
        // bot's own goes out; waiting for it left the disc unsent a second
        // and the server took it back.)
        let i_hold = w.granted == Some(slot) && !w.server_disc && self.flight.is_none();
        let mut touch = None;

        // Before the match (waiting, its countdown): in the room, the doors
        // shut. A round's start: up to the tube, as real players go.
        if matches!(w.phase, 0..=2) {
            self.held_since = None;
            self.throw = None;
            self.flight = None;
            self.plan = None;
            self.launched = 0;
            let (to, doing) = if w.phase == 2 {
                let left = 15.0 - w.phase_t;
                (self.round_start_at(left), if left > 9.0 { "going up to the tube" } else { "waiting to launch" })
            } else {
                (self.room(), "waiting in the room")
            };
            let d = sub(to, self.head);
            // Far off (just joined, a swap): there at once; else as a player floats.
            if len(d) > 8.0 {
                self.head = to;
                self.vel = [0.0; 3];
            } else {
                let v = scale(d, 2.0);
                self.vel = if len(v) > 6.0 { scale(norm(v), 6.0) } else { v };
                self.head = add(self.head, scale(self.vel, dt));
            }
            self.turn_to(if a > 0.0 { 0.0 } else { std::f32::consts::PI }, dt);
            self.doing = doing;
            self.animate(w, dt, None, false);
            return None;
        }
        // Play: the tube takes a waiting player out at its speed.
        if w.play && self.launched == 0 {
            self.launched = 2;
        }
        if self.launched == 2 {
            if self.head[2].abs() > 40.0 {
                let mouth = self.round_start_at(0.0);
                self.vel = [(mouth[0] - self.head[0]) * 2.0, (mouth[1] - self.head[1]) * 2.0, a * TUBE_SPEED];
                self.head = add(self.head, scale(self.vel, dt));
                self.turn_to(if a > 0.0 { 0.0 } else { std::f32::consts::PI }, dt);
                self.doing = "launching";
                self.animate(w, dt, None, false);
                return None;
            }
            self.launched = 1;
        }
        // Before a match and between points players fly about as in play,
        // but nobody takes the disc.
        // After a goal (and at the end): drift and slow, as players do; nobody
        // goes for the disc in the goal.
        if matches!(w.phase, 4 | 5) {
            self.held_since = None;
            self.throw = None;
            self.flight = None;
            self.plan = None;
            self.vel = scale(self.vel, (1.0 - 1.2 * dt).max(0.0));
            self.fly(w, dt, now);
            self.doing = "after the goal";
            self.animate(w, dt, None, false);
            return None;
        }
        if !w.play && !i_hold {
            self.held_since = None;
            self.throw = None;
            self.flight = None;
            if self.launched == 0 {
                self.launched = 1;
            }
            if now >= self.next_decide {
                self.next_decide = now + DECIDE_EVERY;
                self.decide(w, slot, now);
            }
            self.doing = "between points";
            self.fly(w, dt, now);
            self.animate(w, dt, None, false);
            return None;
        }

        // The disc in hand: since when.
        if i_hold {
            self.flight = None;
            self.held_since.get_or_insert(now);
        } else {
            self.held_since = None;
            self.throw = None;
            if w.holder.is_some_and(|h| h != slot) || w.server_disc {
                self.flight = None;
            }
        }

        // The model: where a player would go from here, and whether they let go.
        if now >= self.next_decide {
            self.next_decide = now + DECIDE_EVERY;
            self.decide(w, slot, now);
        }

        // Grabs: a loose disc in reach, or a steal.
        let reach = GRAB_REACH;
        let mine_flying = self.flight.is_some() || (w.holder == Some(slot) && !w.in_hand);
        // Up for grabs: the server's disc in play (the joust: it waits at
        // centre for the first grab), nobody's, or thrown.
        let loose = !mine_flying && (w.server_disc || w.holder.is_none() || !w.in_hand);
        let foe_has = w.in_hand && w.holder.is_some_and(|h| h != slot) && w.holder_team.is_some_and(|t| t != self.team);
        // Going for it: close in, and the nearer arm out to it.
        // Only the team's leader goes for it, unless it comes straight at this bot.
        let coming = {
            let r = sub(self.head, w.disc);
            len(r) < 6.0 && dot(w.disc_vel, norm(r)) > 3.0
        };
        let going = (loose || foe_has) && (self.role == Role::Leader || coming);
        let rel = sub(w.disc, self.head);
        // Where the disc will be by the time the body gets there.
        let lead_t = (len(rel) / CRUISE.max(len(self.vel))).min(0.6);
        self.chase = (going && len(rel) < 4.0).then_some(add(w.disc, scale(w.disc_vel, lead_t)));
        if going && len(rel) < 1.0 {
            let (l, r) = self.base_offs();
            let h = self.reach.map_or_else(|| if len(sub(rel, l)) < len(sub(rel, r)) { 1 } else { 2 }, |(h, _, _)| h);
            let t = self.reach.map_or(0.0, |(_, t, _)| t);
            self.reach = Some((h, (t + dt * 6.0).min(1.0), w.disc));
        } else if let Some((h, t, to)) = self.reach {
            let t = t - dt * 4.0;
            self.reach = (t > 0.0).then_some((h, t, to));
        }
        let d = self.reach_dist(w.disc);
        let clear = w.disc_walls.is_none_or(|wl| !wl.blocked(self.head, add(w.disc, scale(norm(rel), -0.15)), 0.25));
        if going && d <= reach && clear {
            let since = *self.near_since.get_or_insert(now);
            let react = Duration::from_secs_f32(if loose { 0.05 } else { self.skill.regrab_delay.clamp(0.1, 0.6) });
            let can_ask = self.asked_at.is_none_or(|t| t.elapsed() > Duration::from_millis(300)) && now >= self.regrab_at && now.duration_since(since) >= react;
            if can_ask {
                self.asked_at = Some(now);
                if loose || rnd() < self.skill.steal_prob {
                    touch = Some(Touch::Grab { believed: w.holder_handle });
                }
            }
        } else {
            self.near_since = None;
        }

        self.fly(w, dt, now);
        let force = std::mem::take(&mut self.throw_new);
        let thrown = self.animate(w, dt, self.throw.map(|(_, by)| by.saturating_duration_since(now).as_secs_f32()), force);
        // The throw leaves the hand where the clip lets go (or at the latest).
        if let Some((v, by)) = self.throw
            && i_hold
            && (thrown || now >= by)
        {
            let from = self.hand_pos();
            self.flight = Some((from, v, now));
            self.throw = None;
            self.held_since = None;
            self.regrab_at = now + Duration::from_secs_f32(self.skill.regrab_delay.max(0.25));
            touch = Some(Touch::Release);
        }
        self.step_flight(w, dt, slot);
        touch
    }

    /// The bot's own side of things, for the model.
    fn situation_features(&self, w: &World, slot: u16, now: Instant) -> [f32; bot_model::FEATURES] {
        let holder = match w.holder {
            _ if w.server_disc || !w.in_hand => Holder::Free,
            None => Holder::Free,
            Some(h) if h == slot => Holder::Me,
            Some(_) if w.holder_team == Some(self.team) => Holder::Mate,
            Some(_) => Holder::Foe,
        };
        let others: Vec<Seen> = w
            .players
            .iter()
            .filter(|p| p.slot != slot)
            .map(|p| Seen { pos: p.pos, vel: p.vel, mate: p.team == self.team, has_disc: w.in_hand && w.holder == Some(p.slot) })
            .collect();
        bot_model::features(&Situation {
            orange: self.orange(),
            pos: self.head,
            vel: self.vel,
            disc: w.disc,
            disc_vel: w.disc_vel,
            holder,
            start: false,
            held_for: self.held_since.map_or(0.0, |t| now.duration_since(t).as_secs_f32()),
            others: &others,
        })
    }

    /// Ten times a second: the model's next move, and a throw.
    fn decide(&mut self, w: &World, slot: u16, now: Instant) {
        let model = bot_model::Model::get();
        let out = model.run(&self.situation_features(w, slot, now));
        // A choice drawn as often as players made it, kept for the plan's
        // half second while it stays likely (no dithering between two), then
        // drawn again: a player who stops on a wall pauses, then goes.
        let best = out.moves.best();
        let (choice, chosen) = match self.plan {
            Some(p) if now.duration_since(p.chosen) < Duration::from_millis(500) && out.moves.p[p.choice] >= 0.3 * out.moves.p[best] => (p.choice, p.chosen),
            _ => (out.moves.draw(rnd()), now),
        };
        let m = &out.moves.mean[choice];
        let off = bot_model::canon([m[0], m[1], m[2]], self.orange());
        self.plan = Some(Plan { at: now, chosen, choice, to: add(self.head, off) });
        self.doing = match () {
            _ if self.held_since.is_some() => "carrying the disc",
            _ if w.server_disc => "going for the disc",
            _ if w.in_hand && w.holder_team == Some(self.team) => "supporting",
            _ if w.in_hand => "defending",
            _ => "going for the disc",
        };
        self.follow_objective(w, slot, now);

        // Holding: let go now? The model gives the chance of a throw within
        // 0.3 s (three decisions); this decision's share of it.
        if let Some(since) = self.held_since
            && self.throw.is_none()
            && now.duration_since(since).as_secs_f32() >= self.skill.min_hold.max(0.15)
        {
            let p = 1.0 - (1.0 - out.release.clamp(0.0, 0.999)).powf(1.0 / 3.0);
            if rnd() < p {
                let t = &out.throw.mean[out.throw.best()];
                let v = bot_model::canon([t[0], t[1], t[2]], self.orange());
                let v = self.aim(w, slot, v);
                // Into a wall: the goal or a teammate in the clear instead, or keep it.
                if let Some(v) = self.clear_throw(w, slot, v) {
                    self.throw = Some((v, now + Duration::from_millis(1000)));
                    self.throw_new = true;
                    self.doing = "throwing";
                }
            }
        }
    }

    /// This bot's part in its team's play, worked out alike by every bot
    /// of the team from the same arena: the one nearest the disc leads (goes
    /// for it, or presses its carrier), the nearest of the rest to home
    /// defends, the others get open for a pass; with a teammate carrying,
    /// all but the defender get open. Then the way there round the walls.
    fn follow_objective(&mut self, w: &World, slot: u16, now: Instant) {
        let a = self.attack();
        let home = [0.0, 0.0, -a * (GOAL_Z - 2.0)];
        let mut mates: Vec<&OtherC> = w.players.iter().filter(|p| p.team == self.team).collect();
        mates.sort_by_key(|p| p.slot);
        let nearest = |t: [f32; 3], skip: &[u16]| mates.iter().filter(|p| !skip.contains(&p.slot)).min_by(|x, y| len(sub(x.pos, t)).total_cmp(&len(sub(y.pos, t)))).map(|p| p.slot);
        let carrier = w.granted.or(if w.in_hand && !w.server_disc { w.holder } else { None });
        let mate_has = carrier.is_some_and(|c| mates.iter().any(|m| m.slot == c));
        let foe_has = carrier.is_some() && !mate_has;
        let leader = if mate_has { carrier } else { nearest(w.disc, &[]) };
        let defender = nearest(home, &[leader.unwrap_or(u16::MAX)]);
        self.role = if self.held_since.is_some() {
            Role::Carrier
        } else if leader == Some(slot) {
            Role::Leader
        } else if defender == Some(slot) && mates.len() > 2 {
            Role::Defender
        } else {
            Role::Open
        };
        if self.held_since.is_some() {
            return;
        }
        let supporters: Vec<u16> = mates.iter().map(|m| m.slot).filter(|s| Some(*s) != leader && (Some(*s) != defender || mates.len() <= 2)).collect();
        let (target, why) = match self.role {
            Role::Leader if foe_has => (w.disc, "pressing the carrier"),
            Role::Leader => (add(w.disc, scale(w.disc_vel, 0.3)), "going for the disc"),
            Role::Defender => (if foe_has { home } else { add(home, [0.0, 0.0, a * 6.0]) }, if foe_has { "getting back to save" } else { "staying back" }),
            _ => {
                // An open lane ahead of the disc: spread across the arena,
                // inside it, and away from the other team.
                let j = supporters.iter().position(|s| *s == slot).unwrap_or(0);
                let lanes = [[-6.0, 2.5], [6.0, -2.5], [0.0, 5.0], [0.0, -5.0]];
                let l = lanes[j % lanes.len()];
                let mut spot = [w.disc[0] + l[0], w.disc[1] + l[1], (w.disc[2] + a * 9.0).clamp(-30.0, 30.0)];
                spot[0] = spot[0].clamp(-11.0, 11.0);
                spot[1] = spot[1].clamp(-6.0, 6.0);
                for f in w.players.iter().filter(|p| p.team != self.team) {
                    let d = sub(spot, f.pos);
                    if len(d) < 4.0 {
                        spot = add(spot, scale(norm(d), 4.0 - len(d)));
                    }
                }
                (spot, "getting open for a pass")
            }
        };
        self.doing = why;
        // Keep to a target a while: re-picked each decision, small changes
        // had the body flip back and forth.
        let target = match self.target {
            Some((old, since)) if now.duration_since(since) < Duration::from_millis(1200) && len(sub(old, target)) < 4.0 => old,
            _ => {
                self.target = Some((target, now));
                target
            }
        };
        let far = len(sub(target, self.head));
        if far < 1.5 {
            return;
        }
        let mut to = target;
        // Slow and far: a teammate on the way to push off.
        if far > 12.0 && len(self.vel) < 4.0 && !self.gripping {
            let dir = norm(sub(target, self.head));
            if let Some(m) = mates
                .iter()
                .filter(|m| m.slot != slot)
                .filter(|m| {
                    let d = sub(m.pos, self.head);
                    len(d) < 7.0 && len(d) > 1.0 && dot(norm(d), dir) > 0.5
                })
                .min_by(|x, y| len(sub(x.pos, self.head)).total_cmp(&len(sub(y.pos, self.head))))
            {
                to = m.pos;
                self.doing = "regrabbing off a teammate";
            }
        }
        let aim = super::bot_nav::arena(w.walls).map_or(to, |n| n.steer(self.head, to));
        let d = sub(aim, self.head);
        let step = len(d).min(PUSH_TOP * 0.5);
        if let Some(p) = self.plan.as_mut() {
            p.to = add(self.head, scale(norm(d), step));
        }
    }

    /// A throw with a clear line: this one when nothing is in its way for
    /// the first 15 m (or to the goal), else straight at the goal or the
    /// teammate furthest up the arena that the bot can see, else none.
    fn clear_throw(&self, w: &World, slot: u16, v: [f32; 3]) -> Option<[f32; 3]> {
        let Some(walls) = w.disc_walls else { return Some(v) };
        let from = self.hand_pos();
        let speed = len(v).max(1.0);
        let goal = [0.0, 0.0, self.attack() * GOAL_Z];
        let a = self.attack();
        // The disc is 27 cm across: its edges too, not only its centre.
        let clear = |to: [f32; 3]| {
            let d = norm(sub(to, from));
            let side = norm(cross(d, [0.0, 1.0, 0.0]));
            let up = cross(side, d);
            [[0.0; 3], scale(side, 0.18), scale(side, -0.18), scale(up, 0.18), scale(up, -0.18)]
                .iter()
                .all(|o| !walls.blocked(add(from, *o), add(to, *o), 0.15))
        };
        // Not back toward its own goal (a pass may go a little back).
        let forward = |dir: [f32; 3]| dir[2] * a > -0.35;
        let ahead = len(sub(goal, from)).min(20.0);
        if forward(norm(v)) && clear(add(from, scale(norm(v), ahead))) {
            return Some(v);
        }
        if len(sub(goal, from)) < 40.0 && clear(goal) {
            return Some(scale(norm(sub(goal, from)), speed.max(SHOT_MIN)));
        }
        w.players
            .iter()
            .filter(|p| p.slot != slot && p.team == self.team && len(sub(p.pos, from)) < 25.0)
            .map(|p| add(p.pos, scale(p.vel, len(sub(p.pos, from)) / speed)))
            .filter(|lead| (lead[2] - from[2]) * a > -2.0 && clear(*lead))
            .max_by(|x, y| (x[2] * a).total_cmp(&(y[2] * a)))
            .map(|lead| scale(norm(sub(lead, from)), speed.clamp(PASS_MIN, PASS_MAX)))
    }

    /// The model's throw, pulled onto the goal or a teammate when it is
    /// close to one (the level's accuracy decides how well); otherwise (a
    /// bank, a clear) as the model threw it.
    fn aim(&mut self, w: &World, slot: u16, v: [f32; 3]) -> [f32; 3] {
        let from = self.hand_pos();
        let speed = len(v).clamp(self.skill.min_throw.min(6.0), self.skill.max_throw.max(8.0));
        let dir = norm(v);
        let goal = [0.0, 0.0, self.attack() * GOAL_Z];
        let to_goal = sub(goal, from);
        if dot(dir, norm(to_goal)) > 25f32.to_radians().cos() && len(to_goal) < 45.0 {
            let miss = self.skill.miss_first_shot && self.shots == 0;
            let err = if miss { 2.5 } else { 0.2 + (1.0 - self.skill.shot_accuracy) * 2.0 };
            self.shots += 1;
            return scale(norm(sub(add(goal, jitter(err)), from)), speed.max(SHOT_MIN));
        }
        let mate = w
            .players
            .iter()
            .filter(|p| p.slot != slot && p.team == self.team)
            .map(|p| {
                let lead = add(p.pos, scale(p.vel, len(sub(p.pos, from)) / speed.max(1.0)));
                (lead, dot(dir, norm(sub(lead, from))))
            })
            .filter(|(lead, c)| *c > 20f32.to_radians().cos() && (lead[2] - from[2]) * self.attack() > -2.0)
            .max_by(|x, y| x.1.total_cmp(&y.1));
        if let Some((lead, _)) = mate {
            let err = (1.0 - self.skill.pass_accuracy) * self.skill.pass_offset * 0.5;
            let s = speed.clamp(PASS_MIN, PASS_MAX);
            return scale(norm(sub(add(lead, jitter(err)), from)), s);
        }
        scale(dir, speed)
    }

    /// Zero g, as a player moves: toward the model's waypoint, slowly on
    /// the hand thrusters (no faster than `THRUST_TOP` that way), quickly
    /// only while a hand is on a wall or another player (a push off, a
    /// regrab); the walls stop the body. The disc's carrier is held to
    /// `CARRY_TOP`, as the game holds a real one.
    fn fly(&mut self, w: &World, dt: f32, now: Instant) {
        let grip = self.grip(w, now);
        let want = match self.plan {
            // Closing in on the disc: the head an arm's length short of it.
            _ if self.chase.is_some() => {
                let to = self.chase.unwrap_or(self.head);
                let rel = sub(to, self.head);
                let gap = sub(rel, scale(norm(rel), ARM * 0.8));
                scale(norm(gap), (len(gap) * 3.0).min(CRUISE + 1.0))
            }
            Some(p) => {
                // Toward the waypoint at a player's pace, slowing to arrive.
                let d = sub(p.to, self.head);
                scale(norm(d), (len(d) * 1.2).min(CRUISE))
            }
            None => self.vel,
        };
        // A push: a hand on a wall or player behind the way to go (or a grab
        // to stop), a short hard shove, then a moment before the next.
        let mut pushing = now < self.push_until;
        if !pushing && grip && now >= self.push_ready {
            let faster = len(want) > len(self.vel) + 1.5 && dot(self.grip_dir, norm(want)) < 0.3;
            let stop = len(want) + 2.0 < len(self.vel);
            if faster || stop {
                self.push_until = now + Duration::from_millis(200);
                self.push_ready = now + Duration::from_millis(900);
                pushing = true;
            }
        }
        let (cap_acc, top) = if pushing { (PUSH_ACCEL, PUSH_TOP.min(self.skill.max_speed.max(3.0))) } else { (THRUST, THRUST_TOP) };
        let mut acc = scale(sub(want, self.vel), 1.0 / 0.25);
        let l = len(acc);
        if l > cap_acc {
            acc = scale(acc, cap_acc / l);
        }
        let mut v = add(self.vel, scale(acc, dt));
        // Above `top` a push or thrust may turn or slow the body, not speed it up.
        let limit = top.max(len(self.vel));
        if len(v) > limit {
            v = scale(v, limit / len(v));
        }
        if self.held_since.is_some() && len(v) > CARRY_TOP {
            let s = len(v);
            v = scale(v, (s - (s - CARRY_TOP) * (dt * 8.0).min(1.0)) / s);
        }
        self.vel = v;
        // The walls: a body is about `BODY` round; what a wall blocks of the
        // move bounces off a little, the rest goes on along the wall.
        for axis in 0..3 {
            let step = self.vel[axis] * dt;
            if step == 0.0 {
                continue;
            }
            // The whole body, head to feet, not only the head. Not in a tube:
            // its barrier is in the level's collision but players fly through.
            let in_tube = self.head[2].abs() > 36.5 && [(0.0, 4.5), (4.3, 1.46), (-4.3, 1.46)].iter().any(|(x, y)| ((self.head[0] - x).powi(2) + (self.head[1] - y).powi(2)).sqrt() < 2.2);
            let hits = !in_tube && w.walls.is_some_and(|wl| {
                BODY_POINTS.iter().any(|drop| {
                    let from = [self.head[0], self.head[1] - drop, self.head[2]];
                    let mut probe = from;
                    probe[axis] += step + BODY.copysign(step);
                    wl.blocked(from, probe, 0.0)
                })
            });
            if hits {
                self.vel[axis] *= -0.2;
            } else {
                self.head[axis] += step;
            }
        }
        // The disc's carrier doesn't take it through a tube's shield.
        if self.held_since.is_some() && self.head[2].abs() > CARRY_Z {
            self.head[2] = CARRY_Z.copysign(self.head[2]);
            if self.vel[2] * self.head[2] > 0.0 {
                self.vel[2] = 0.0;
            }
        }
        // The head: on the disc, or where it is going while carrying it.
        let look = if self.held_since.is_some() {
            if len(self.vel) > 1.0 { self.vel } else { sub([0.0, 0.0, self.attack() * GOAL_Z], self.head) }
        } else {
            sub(w.disc, self.head)
        };
        if look[0].abs() + look[2].abs() > 0.05 {
            self.turn_to(look[0].atan2(look[2]), dt);
        }
    }

    /// A hand can reach a wall or another player now (looked at ten times a second).
    fn grip(&mut self, w: &World, now: Instant) -> bool {
        if now < self.grip_at {
            return self.gripping;
        }
        self.grip_at = now + Duration::from_millis(100);
        let h = self.head;
        let player = w.players.iter().find(|p| p.slot != self.slot && len(sub(p.pos, h)) < 1.3).map(|p| norm(sub(p.pos, h)));
        let wall = w.grip_walls.and_then(|wl| GRIP_DIRS.iter().map(|d| norm(*d)).find(|n| wl.blocked(h, add(h, scale(*n, GRIP_REACH)), 0.0)));
        if let Some(d) = player.or(wall) {
            self.grip_dir = d;
        }
        self.gripping = player.is_some() || wall.is_some();
        self.gripping
    }

    fn turn_to(&mut self, want: f32, dt: f32) {
        let d = wrap(want - self.yaw);
        // A critically damped turn, no faster than a player turns.
        let rate = (d * 6.0).clamp(-TURN, TURN);
        self.yaw_rate += (rate - self.yaw_rate) * (dt * 12.0).min(1.0);
        self.yaw = wrap(self.yaw + self.yaw_rate * dt);
    }

    /// The body and hands for this frame; true when the clip let go of
    /// the disc.
    fn animate(&mut self, w: &World, dt: f32, throw_in: Option<f32>, force: bool) -> bool {
        let lib = bot_pose::Library::get();
        let soon = self.plan.map_or(self.vel, |p| {
            let d = sub(p.to, self.head);
            scale(d, 2.0)
        });
        let disc = sub(w.disc, self.head);
        let closing = -dot(norm(disc), sub(w.disc_vel, self.vel));
        let catch_in = (self.held_since.is_none() && closing > 0.5).then(|| len(disc) / closing);
        let q = bot_pose::Query {
            vel: bot_pose::to_head(self.vel, self.yaw),
            vel_soon: bot_pose::to_head(soon, self.yaw),
            holding: self.held_since.is_some(),
            disc: bot_pose::to_head(disc, self.yaw),
            throw_in,
            catch_in,
            yaw_rate: self.yaw_rate,
        };
        let f = self.anim.step(lib, &q, dt, force);
        self.pose = f.pose;
        if f.hand != 0 {
            self.hand = f.hand;
        }
        f.thrown
    }

    /// The hands from the head, in the world (left, right).
    fn hand_offs(&self) -> ([f32; 3], [f32; 3]) {
        let (mut l, mut r) = self.base_offs();
        // An arm out for the disc: toward it, no longer than an arm.
        if let Some((h, t, to)) = self.reach {
            let mut want = sub(to, self.head);
            if len(want) > ARM {
                want = scale(norm(want), ARM);
            }
            let hand = if h == 1 { &mut l } else { &mut r };
            *hand = std::array::from_fn(|k| lerp(hand[k], want[k], t));
        }
        (l, r)
    }

    /// The hands from the head as the clip has them.
    fn base_offs(&self) -> ([f32; 3], [f32; 3]) {
        let p = &self.pose;
        (bot_pose::to_world([p[16], p[17], p[18]], self.yaw), bot_pose::to_world([p[19], p[20], p[21]], self.yaw))
    }

    /// The hand holding the disc (or that would take it).
    fn hand_pos(&self) -> [f32; 3] {
        let (l, r) = self.hand_offs();
        add(self.head, if self.hand == 1 { l } else { r })
    }

    /// How far the disc is from the nearer hand.
    fn reach_dist(&self, disc: [f32; 3]) -> f32 {
        let (l, r) = self.hand_offs();
        len(sub(disc, add(self.head, l))).min(len(sub(disc, add(self.head, r))))
    }

    /// A thrown disc: on along its flight, off the walls, until someone
    /// else has it or the server takes it.
    fn step_flight(&mut self, w: &World, dt: f32, slot: u16) -> Option<([f32; 3], [f32; 3])> {
        let (p, v, since) = self.flight?;
        if since.elapsed() > Duration::from_secs(120) || (w.holder.is_some() && w.holder != Some(slot)) || w.server_disc {
            self.flight = None;
            return None;
        }
        let (p, v) = super::disc_sim::step_on(w.map, p, v, dt);
        self.flight = Some((p, v, since));
        Some((p, v))
    }


}

#[cfg(test)]
mod tests {
    use super::*;

    fn world(t: f64, slot: u16, team: u8, play: bool, launch: bool, players: &[OtherC]) -> WorldC {
        WorldC {
            t,
            slot,
            team,
            level: 3,
            map: super::super::msg::LEVEL_ARENA,
            play: u8::from(play),
            launch: u8::from(launch),
            disc: [0.0, 0.0, 0.0],
            disc_vel: [0.0; 3],
            holder: -1,
            holder_handle: u32::MAX,
            holder_team: -1,
            in_hand: 1,
            granted: -1,
            phase: if launch { 2 } else if play { 3 } else { 0 },
            phase_t: if launch { (t - 10.0) as f32 } else { 0.0 },
            server_disc: 1,
            players: players.as_ptr(),
            n_players: players.len(),
        }
    }

    /// Bots from joining through a match: never through a wall, and a new
    /// one starts in its room, not at centre.
    #[test]
    fn bots_stay_inside_the_walls() {
        let walls = super::super::walls::of(super::super::msg::LEVEL_ARENA).unwrap();
        let mut bots: Vec<Brain> = (0..4).map(|n| Brain::new(Init { team: (n % 2) as u8, ..Init::default() })).collect();
        let mut prev: Vec<Option<[f32; 3]>> = vec![None; 4];
        let mut crossed = Vec::new();
        for f in 0..(72 * 40) {
            let t = f as f64 / 72.0;
            // 10 s before the match, a 5 s countdown, then play.
            let (play, launch) = (t >= 15.0, (10.0..15.0).contains(&t));
            let players: Vec<OtherC> = bots.iter().enumerate().map(|(n, b)| OtherC { slot: n as u16, team: b.team, pos: b.head, vel: b.vel }).collect();
            for (n, b) in bots.iter_mut().enumerate() {
                let o = b.step(&world(t, n as u16, (n % 2) as u8, play, launch, &players), &players);
                if f == 0 {
                    assert!(o.head[2].abs() > 50.0, "bot {n} starts in its room: {:?}", o.head);
                }
                // The tube's gates are shut in the collision and open at a launch.
                if let Some(p) = prev[n]
                    && !launch
                    && o.doing() != "launching"
                    && walls.blocked(p, o.head, 0.0)
                {
                    crossed.push((n, t, p, o.head));
                }
                prev[n] = Some(o.head);
            }
        }
        assert!(crossed.is_empty(), "{} steps through walls, first: {:?}", crossed.len(), &crossed[..crossed.len().min(5)]);
    }
}

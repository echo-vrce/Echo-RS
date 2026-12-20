//! Arena bots: players the server plays itself, at the game's own skill
//! levels, that fill a short team and give their seat to the next real
//! player who joins it.
//!
//! A bot is a peer of the session like any other, at an address no real
//! player has (`0.0.0.0:<n>`). It has a client transport of its own: what it
//! does (its body, its pose, its grabs and throws, the disc in its hand)
//! goes through the session as a real game's packets would, so the arena's
//! rules, grants, goals, stats and relays treat it as a player. What it sees
//! it reads from the session itself (`World`), not from packets: the
//! server's packets to it are only taken in for their acks.
//!
//! What it sends is a real PC client's own messages (`data/bot_templates.txt`,
//! from `captures/native-2p-20261115`) with the bot's fields written in: its
//! identity, the stock loadout, and each frame its body (head) position,
//! rotation and velocity, its hands, and the disc while it has it.
//!
//! Skill: the game's own table, `mp_arena_ai_difficulty.json` (balance
//! folder of the game's sourcedb): seven levels from `very_easy` to
//! `very_hard`, each with the values native's arena bots play by. The brain
//! here is simpler than native's (no wall grabs, punches, stuns or blocks),
//! but it reads the same values: shot and pass accuracy, throw and pass
//! speeds, hold time, regrab delay, steal and goalie catch chances, catch
//! reach, push-off speed and boost cooldown, how long it waits before going
//! for a loose disc, and the first-shot miss.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use super::msg::{self, DISC_OBJECT_ID, PHYSICS, PLAYER_STATE};
use super::bot_brain::{Init, OtherC, Out, WorldC};
use super::bot_host;
use super::transport::{SessionCrypto, Transport};

// ── The game's skill table (in the brain) ────────────────────────────────

pub use super::bot_brain::{DEFAULT_LEVEL, LEVELS};

/// A level name as a host types it: the table's (`medium_hard`), with
/// spaces or dashes, or its number 1-7.
pub fn parse_level(s: &str) -> Option<&'static str> {
    let k = s.trim().to_ascii_lowercase().replace(['-', ' '], "_");
    if let Ok(n) = k.parse::<usize>() {
        return LEVELS.get(n.checked_sub(1)?).copied();
    }
    let k = match k.as_str() {
        "veryeasy" => "very_easy",
        "veryhard" => "very_hard",
        "easymedium" => "easy_medium",
        "mediumhard" => "medium_hard",
        k => k,
    };
    LEVELS.iter().copied().find(|l| *l == k)
}

// ── Host commands ───────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fill {
    /// No bots unless the host adds them.
    Off,
    /// Public arena: the short team is topped up to the other's size.
    Even,
    /// Public arena: both teams topped up to full.
    Full,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Cmd {
    /// A bot on this team (None: the smaller one), at this level.
    Add { team: Option<u8>, level: &'static str },
    /// One bot off this team (None: every bot).
    Remove { team: Option<u8> },
    /// Every bot (on this team, if given) plays at this level from now on.
    Level { team: Option<u8>, level: &'static str },
}

struct Settings {
    fill: Fill,
    fill_level: &'static str,
    /// How long a team is short before the fill adds a bot.
    fill_wait: Duration,
    /// A full fill's players a team (None: as many as a team holds).
    fill_team: Option<usize>,
}

pub const DEFAULT_FILL_WAIT: Duration = Duration::from_secs(8);

static SETTINGS: parking_lot::Mutex<Settings> = parking_lot::const_mutex(Settings { fill: Fill::Even, fill_level: DEFAULT_LEVEL, fill_wait: DEFAULT_FILL_WAIT, fill_team: None });
/// A command waiting for its game server (None: every one), when it came,
/// and the game servers that have taken it (for every one's).
struct Queued {
    instance: Option<u32>,
    cmd: Cmd,
    at: Instant,
    taken: Vec<u32>,
}

static QUEUE: parking_lot::Mutex<Vec<Queued>> = parking_lot::const_mutex(Vec::new());
/// A command for every game server is kept this long, for each to take it.
const BROADCAST_FOR: Duration = Duration::from_secs(3);

pub fn fill() -> (Fill, &'static str) {
    let s = SETTINGS.lock();
    (s.fill, s.fill_level)
}

pub fn set_fill(fill: Fill, level: Option<&'static str>) {
    let mut s = SETTINGS.lock();
    s.fill = fill;
    if let Some(l) = level {
        s.fill_level = l;
    }
}

pub fn fill_wait() -> Duration {
    SETTINGS.lock().fill_wait
}

pub fn set_fill_wait(wait: Duration) {
    SETTINGS.lock().fill_wait = wait;
}

pub fn fill_team() -> Option<usize> {
    SETTINGS.lock().fill_team
}

pub fn set_fill_team(n: Option<usize>) {
    SETTINGS.lock().fill_team = n.filter(|n| *n > 0);
}

/// The commands for game server `instance`, taken off the queue.
pub fn take(instance: u32) -> Vec<Cmd> {
    let mut q = QUEUE.lock();
    if q.is_empty() {
        return Vec::new();
    }
    let mut mine = Vec::new();
    q.retain_mut(|e| match e.instance {
        Some(i) if i == instance => {
            mine.push(e.cmd.clone());
            false
        }
        None if e.at.elapsed() > BROADCAST_FOR => false,
        None => {
            if !e.taken.contains(&instance) {
                e.taken.push(instance);
                mine.push(e.cmd.clone());
            }
            true
        }
        _ => true,
    });
    mine
}

fn parse_team(s: &str) -> Option<Option<u8>> {
    match s.to_ascii_lowercase().as_str() {
        "blue" | "b" | "0" => Some(Some(0)),
        "orange" | "o" | "1" => Some(Some(1)),
        "auto" | "any" | "all" => Some(None),
        _ => None,
    }
}

const USAGE: &str = "bot add <instance|all> <blue|orange|auto> [level] | bot remove <instance|all> [blue|orange|all] | bot level <instance|all> <level> [blue|orange] | bot fill <off|even|full> [level] [wait <s>]; levels: very_easy easy easy_medium medium medium_hard hard very_hard (or 1-7)";

/// A `bot ...` command line from the launcher or the VM app: queued for its
/// game server(s), or applied (fill). The answer is what to log.
pub fn command(line: &str) -> Result<String, String> {
    let w: Vec<&str> = line.split_whitespace().collect();
    if w.first() != Some(&"bot") {
        return Err(USAGE.into());
    }
    let level_at = |i: usize| -> Result<Option<&'static str>, String> {
        match w.get(i) {
            None => Ok(None),
            Some(s) => parse_level(s).map(Some).ok_or_else(|| format!("not a bot level: {s} ({USAGE})")),
        }
    };
    if w.get(1) == Some(&"fill") {
        let mode = match w.get(2).copied() {
            Some("off") => Fill::Off,
            Some("even" | "on") => Fill::Even,
            Some("full") => Fill::Full,
            _ => return Err(USAGE.into()),
        };
        // `bot fill <mode> [level] [wait <s>]`
        let (level_word, wait_at) = match w.get(3) {
            Some(&"wait") => (None, Some(4)),
            Some(_) => (Some(3), (w.get(4) == Some(&"wait")).then_some(5)),
            None => (None, None),
        };
        let level = level_word.map_or(Ok(None), level_at)?;
        if let Some(i) = wait_at {
            let secs: f32 = w.get(i).and_then(|v| v.parse().ok()).filter(|v: &f32| (0.0..=600.0).contains(v)).ok_or_else(|| USAGE.to_string())?;
            set_fill_wait(Duration::from_secs_f32(secs));
        }
        set_fill(mode, level);
        let (f, l) = fill();
        return Ok(format!("bot fill: {f:?}, level {l}, wait {:.1} s", fill_wait().as_secs_f32()));
    }
    let instance = match w.get(2).copied() {
        Some("all") => None,
        Some(n) => Some(n.parse::<u32>().map_err(|_| format!("not a game server number: {n} ({USAGE})"))?),
        None => return Err(USAGE.into()),
    };
    let cmd = match w.get(1).copied() {
        Some("add") => {
            let team = w.get(3).map_or(Some(None), |t| parse_team(t)).ok_or_else(|| USAGE.to_string())?;
            Cmd::Add { team, level: level_at(4)?.unwrap_or(fill().1) }
        }
        Some("remove") => Cmd::Remove { team: w.get(3).map_or(Some(None), |t| parse_team(t)).ok_or_else(|| USAGE.to_string())? },
        Some("level") => {
            let level = level_at(3)?.ok_or_else(|| USAGE.to_string())?;
            Cmd::Level { team: w.get(4).map_or(Some(None), |t| parse_team(t)).ok_or_else(|| USAGE.to_string())?, level }
        }
        _ => return Err(USAGE.into()),
    };
    let what = format!("{cmd:?} for {}", instance.map_or("every game server".into(), |i| format!("game server {i}")));
    QUEUE.lock().push(Queued { instance, cmd, at: Instant::now(), taken: Vec::new() });
    Ok(what)
}

// ── Templates ───────────────────────────────────────────────────────────────

struct Templates {
    entrant: Vec<u8>,
    loadout: Vec<u8>,
    equipment: Vec<u8>,
    body: [u8; 64],
    pose: [u8; 64],
    disc_held: [u8; 64],
    disc_free: [u8; 64],
}

fn templates() -> &'static Templates {
    static T: OnceLock<Templates> = OnceLock::new();
    T.get_or_init(|| {
        let mut m: HashMap<&str, Vec<u8>> = HashMap::new();
        for l in include_str!("data/bot_templates.txt").lines().filter(|l| !l.starts_with('#')) {
            if let Some((k, v)) = l.split_once('=') {
                m.insert(k.trim(), hex(v.trim()));
            }
        }
        let a64 = |k: &str| -> [u8; 64] { m[k].as_slice().try_into().expect("64-byte template") };
        Templates {
            entrant: m["entrant"].clone(),
            loadout: m["loadout"].clone(),
            equipment: m["equipment"].clone(),
            body: a64("body"),
            pose: a64("pose"),
            disc_held: a64("disc_held"),
            disc_free: a64("disc_free"),
        }
    })
}

fn hex(s: &str) -> Vec<u8> {
    (0..s.len() / 2).map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).expect("template hex")).collect()
}

// ── Packed fields (the engine's BitPackReal / BitPackQuat) ──────────────────

struct BitW<'a> {
    d: &'a mut [u8],
    at: usize,
}

impl BitW<'_> {
    fn write(&mut self, n: usize, v: u64) {
        for k in 0..n {
            let i = self.at + k;
            let m = 1u8 << (i & 7);
            if (v >> k) & 1 == 1 {
                self.d[i >> 3] |= m;
            } else {
                self.d[i >> 3] &= !m;
            }
        }
        self.at += n;
    }

    fn real(&mut self, (min, max, step): (f32, f32, f32), v: f32) {
        let steps = ((max - min) / step).ceil() as u64;
        let bits = 64 - steps.leading_zeros() as usize;
        let n = ((v.clamp(min, max) - min) / step).round() as u64;
        self.write(bits, n.min(steps));
    }

    fn vec(&mut self, r: (f32, f32, f32), v: [f32; 3]) {
        for x in v {
            self.real(r, x);
        }
    }

    /// The largest component's index, then the other three over
    /// [-1/sqrt2, 1/sqrt2] in `bits` each (the largest made positive).
    fn quat(&mut self, bits: usize, q: [f32; 4]) {
        let n = (q.iter().map(|x| x * x).sum::<f32>()).sqrt().max(1e-6);
        let mut q = q.map(|x| x / n);
        let sel = (0..4).max_by(|a, b| q[*a].abs().total_cmp(&q[*b].abs())).unwrap_or(3);
        if q[sel] < 0.0 {
            q = q.map(|x| -x);
        }
        self.write(2, sel as u64);
        let mask = ((1u64 << bits) - 1) as f32;
        for (i, x) in q.iter().enumerate() {
            if i != sel {
                let c = ((x + std::f32::consts::FRAC_1_SQRT_2) / std::f32::consts::SQRT_2 * mask).round().clamp(0.0, mask);
                self.write(bits, c as u64);
            }
        }
    }

    fn skip(&mut self, n: usize) {
        self.at += n;
    }
}

const POS: (f32, f32, f32) = (-250.0, 250.0, 0.001);
const VEL: (f32, f32, f32) = (-48.0, 48.0, 0.03125);
const HAND: (f32, f32, f32) = (-2.0, 2.0, 0.001);

/// A body record (`SR15NetPhysicsSimStateEvent`, the body object): its
/// position is the head's. The 64-bit component id after the 11 flag bits
/// is the player's slot.
pub fn body_record(slot: u16, generation: u16, stamp: u32, head: [f32; 3], ori: [f32; 4], vel: [f32; 3]) -> [u8; 64] {
    let mut d = templates().body;
    d[0..2].copy_from_slice(&slot.to_le_bytes());
    d[2..4].copy_from_slice(&generation.to_le_bytes());
    d[8..12].copy_from_slice(&stamp.to_le_bytes());
    let mut w = BitW { d: &mut d, at: 192 + 11 };
    w.write(64, u64::from(slot));
    w.vec(POS, head);
    w.quat(10, ori);
    w.vec(VEL, vel);
    d
}

/// A player state (`SR15NetPlayerStateMsg`): the body basis, the hands'
/// rotations, the velocity and the hands' offsets from the head (world).
pub fn pose_record(slot: u16, generation: u16, stamp: u32, [basis, lq, rq]: [[f32; 4]; 3], vel: [f32; 3], l_off: [f32; 3], r_off: [f32; 3]) -> [u8; 64] {
    let mut d = templates().pose;
    d[0..2].copy_from_slice(&slot.to_le_bytes());
    d[2..4].copy_from_slice(&generation.to_le_bytes());
    d[8..12].copy_from_slice(&stamp.to_le_bytes());
    let mut w = BitW { d: &mut d, at: 128 };
    w.quat(10, basis);
    w.quat(10, lq);
    w.quat(10, rq);
    w.vec(VEL, vel);
    w.skip(28 + 4 * 16); // state bits, what each hand holds: the template's
    w.skip(9 + 9 + 9); // back and forward bend, rest pose height: the template's
    w.vec(HAND, l_off);
    w.vec(HAND, r_off);
    d
}

/// The disc as its holder sends it: in a hand (`held`) or thrown.
pub fn disc_record(slot: u16, generation: u16, stamp: u32, resets: u8, held: bool, pos: [f32; 3], vel: [f32; 3]) -> [u8; 64] {
    let t = templates();
    let mut d = if held { t.disc_held } else { t.disc_free };
    d[0..2].copy_from_slice(&slot.to_le_bytes());
    d[2..4].copy_from_slice(&generation.to_le_bytes());
    d[4..8].copy_from_slice(&DISC_OBJECT_ID.to_le_bytes());
    d[8..12].copy_from_slice(&stamp.to_le_bytes());
    d[24] = (d[24] & 0xf0) | (resets & 0xf);
    msg::write_disc_transform(&mut d, (pos[0] * 1000.0) as i32, (pos[1] * 1000.0) as i32, (pos[2] * 1000.0) as i32);
    msg::write_disc_velocity(&mut d, vel);
    d
}

/// The bot's lobby entrant state, as a spawned player's game sends it
/// (native capture 2026-11-15, the state after loading): platform BOT, its
/// id text (`DMO|<account hex>`), its name, then [flags u16][slot u16]
/// [generation u16][team u16] and the JSON with `"spawned":true`. A game
/// draws no body for an entrant without its team and generation.
pub fn entrant_state(account: u64, name: &str, slot: u16, generation: u16, team: u8) -> Vec<u8> {
    let t = &templates().entrant;
    let mut d = t[..0x68].to_vec();
    d[0..8].copy_from_slice(&BOT_PLATFORM.to_le_bytes());
    d[8..16].copy_from_slice(&account.to_le_bytes());
    let id = format!("DMO|{account:016x}");
    d[24..60].fill(0);
    d[24..24 + id.len().min(35)].copy_from_slice(&id.as_bytes()[..id.len().min(35)]);
    d[60..96].fill(0);
    let n = name.as_bytes();
    d[60..60 + n.len().min(35)].copy_from_slice(&n[..n.len().min(35)]);
    d[0x62..0x64].copy_from_slice(&slot.to_le_bytes());
    d[0x64..0x66].copy_from_slice(&generation.to_le_bytes());
    d[0x66..0x68].copy_from_slice(&u16::from(team).to_le_bytes());
    d.extend_from_slice(br#"{"invr":true,"voip":{"muted":false,"deafened":false,"channelmask":4294967295,"modeffect":0.0},"bodytype":-2076784106321327439,"mm":{"gametype":-1,"status":11},"partyid":0,"teamname":"","purchasedcombat":true,"afk":false,"spawned":true}"#);
    d.push(0);
    d
}

pub fn loadout(slot: u16) -> Vec<u8> {
    let mut d = templates().loadout.clone();
    d[0..8].copy_from_slice(&u64::from(slot).to_le_bytes());
    d
}

pub fn equipment() -> Vec<u8> {
    templates().equipment.clone()
}

/// The bots' platform: DMO (demo accounts). A game draws no body for a
/// BOT-platform player (2026-12-20: it logs `Is Bot : true`, applies the
/// loadout, and then shows nothing): it leaves a bot's body to the native
/// server's own bot AI. As DMO players the bots are ordinary remote players,
/// drawn from their body and pose records; their names say they are bots.
pub const BOT_PLATFORM: u64 = 7;

/// The address a bot has as a peer: unspecified, which no real packet comes from.
pub fn addr(n: u16) -> SocketAddr {
    SocketAddr::from(([0, 0, 0, 0], n.max(1)))
}

pub fn is_bot_addr(a: &SocketAddr) -> bool {
    a.ip().is_unspecified()
}

/// The transports of a bot's link: (the server's end, the bot's end).
/// Unencrypted: it never leaves the process.
pub fn link() -> (Transport, Transport) {
    let c = SessionCrypto { out_flags: 0, out_aes: [0; 32], out_mac: [0; 32], out_rnd: [0; 32], out_seq: 0, in_flags: 0, in_aes: [0; 32], in_mac: [0; 32], in_rnd: [0; 32], in_seq: 0 };
    (Transport::new(&c), Transport::new(&c))
}

// ── What a bot sees ─────────────────────────────────────────────────────────

/// The arena as a bot sees it this frame, from the session.
pub struct World {
    /// The disc stamp clock (µs, the server's own).
    pub stamp: u32,
    /// Play is on and the disc may be taken.
    pub play: bool,
    /// The launch: players wait in their rooms, then go through the tubes.
    pub launch: bool,
    pub disc: [f32; 3],
    pub disc_vel: [f32; 3],
    /// Who has the disc, by the server's grant (slot, and its handle as
    /// grabs name it), and whether it is in their hand (else thrown, still
    /// theirs).
    pub holder: Option<u16>,
    pub holder_handle: u32,
    pub holder_team: Option<u8>,
    pub in_hand: bool,
    /// Who the server granted the disc to and has not let go (a throw ends
    /// a grant; the thrower stays the disc's owner while it flies).
    pub granted: Option<u16>,
    /// 0 waiting for players, 1 the match countdown, 2 a round's start (in
    /// the rooms, then the tubes), 3 play, 4 a goal, 5 over; and seconds in it.
    pub phase: u8,
    pub phase_t: f32,
    /// The server has the disc (between points, or parked).
    pub server_disc: bool,
    pub resets: u8,
    /// Every player on a team.
    pub players: Vec<Other>,
    /// The map, for its walls.
    pub map: u64,
}

/// A player on a team, as the bots see them.
#[derive(Clone, Copy, Debug)]
pub struct Other {
    pub slot: u16,
    pub team: u8,
    pub pos: [f32; 3],
    pub vel: [f32; 3],
}

/// What the bot asks of the server this frame.
#[derive(Debug, PartialEq)]
pub enum Touch {
    /// Take the disc from whoever the bot believes has it.
    Grab { believed: u32 },
    /// Let go (a throw).
    Release,
}

// ── The bot ────────────────────────────────────────────────────────────────

pub struct Bot {
    pub addr: SocketAddr,
    /// The bot's end of its link.
    pub t: Transport,
    pub account: u64,
    pub name: String,
    pub level: &'static str,
    /// Added by the server's fill (it may take it away again), not the host.
    pub auto: bool,
    pub team: u8,
    pub slot: Option<u16>,
    pub generation: u16,
    /// The join sequence went out (entrant states, loadout, equipment).
    pub announced: bool,
    pub created: Instant,
    next_tick: Instant,
    pub touch_seq: u16,
    pose_key: u64,
    body_key: u64,
    disc_key: u64,
    /// Its brain (`bot_host`: built in, or a DLL swapped in live).
    brain: Option<bot_host::Mind>,
    /// What the brain made of the last frame.
    last: Out,
}

const TICK: Duration = Duration::from_micros(13_889); // 72 Hz, the game's own

impl Bot {
    pub fn new(n: u16, name: String, team: u8, level: &'static str, auto: bool) -> (Bot, Transport) {
        let (server, client) = link();
        let now = Instant::now();
        let bot = Bot {
            addr: addr(n),
            t: client,
            account: rand::random::<u64>() >> 1,
            name,
            level,
            auto,
            team,
            slot: None,
            generation: 0,
            announced: false,
            created: now,
            next_tick: now,
            touch_seq: 0,
            pose_key: 0x5,
            body_key: 0x0,
            disc_key: 0x7,
            brain: None,
            last: Out::default(),
        };
        (bot, server)
    }

    pub fn set_level(&mut self, level: &'static str) {
        self.level = level;
    }

    /// The bot's handle as grants name it: generation << 16 | slot.
    pub fn handle(&self) -> u32 {
        (u32::from(self.generation) << 16) | u32::from(self.slot.unwrap_or(0))
    }

    pub fn head(&self) -> [f32; 3] {
        self.last.head
    }

    pub fn doing(&self) -> &str {
        self.last.doing()
    }

    /// Puts the bot somewhere (a new brain takes it on from there).
    pub fn place(&mut self, head: [f32; 3], vel: [f32; 3], launched: bool) {
        self.last.head = head;
        self.last.vel = vel;
        self.last.launched = u8::from(launched);
        self.brain = None;
    }

    /// Every 2 s: time for a debug line about what the bot does.
    pub fn log_due(&mut self, now: Instant) -> bool {
        if now.duration_since(self.created) >= Duration::from_secs(2) {
            self.created = now;
            return true;
        }
        false
    }

    pub fn due(&self, now: Instant) -> bool {
        now >= self.next_tick
    }

    pub fn next_at(&self) -> Instant {
        self.next_tick
    }

    /// One frame of play: the brain's move, and what to ask the server.
    /// Records for the link go on the bot's transport.
    pub fn tick(&mut self, w: &World, now: Instant) -> Option<Touch> {
        self.next_tick = now + TICK;
        let slot = self.slot?;
        let players: Vec<OtherC> = w.players.iter().map(|p| OtherC { slot: p.slot, team: p.team, pos: p.pos, vel: p.vel }).collect();
        let wc = WorldC {
            t: bot_host::clock(now),
            slot,
            team: self.team,
            level: LEVELS.iter().position(|l| *l == self.level).unwrap_or(3) as u8,
            map: w.map,
            play: u8::from(w.play),
            launch: u8::from(w.launch),
            disc: w.disc,
            disc_vel: w.disc_vel,
            holder: w.holder.map_or(-1, i32::from),
            holder_handle: w.holder_handle,
            holder_team: w.holder_team.map_or(-1, i32::from),
            in_hand: u8::from(w.in_hand),
            granted: w.granted.map_or(-1, i32::from),
            phase: w.phase,
            phase_t: w.phase_t,
            server_disc: u8::from(w.server_disc),
            players: players.as_ptr(),
            n_players: players.len(),
        };
        let init = Init { team: self.team, launched: self.last.launched, head: self.last.head, vel: self.last.vel, yaw: self.last.yaw, shots: self.last.shots };
        let o = bot_host::step(&mut self.brain, &init, &wc);
        self.last = o;
        self.send(w, slot, &o);
        match o.touch {
            1 => Some(Touch::Grab { believed: o.believed }),
            2 => Some(Touch::Release),
            _ => None,
        }
    }

    /// This frame's records: the body, the pose, and the disc if it is ours.
    fn send(&mut self, w: &World, slot: u16, o: &Out) {
        let g = self.generation;
        let body = body_record(slot, g, w.stamp, o.head, o.head_ori, o.vel);
        let pose = pose_record(slot, g, w.stamp, [o.basis, o.lq, o.rq], o.vel, o.l_off, o.r_off);
        self.body_key = self.body_key.wrapping_add(0x11);
        self.pose_key = self.pose_key.wrapping_add(0x10);
        self.t.queue_mailbox(PHYSICS, self.body_key, &body);
        self.t.queue_mailbox(PLAYER_STATE, self.pose_key, &pose);
        let disc = match o.disc {
            1 => Some(disc_record(slot, g, w.stamp, w.resets, true, o.disc_pos, o.disc_vel)),
            2 => Some(disc_record(slot, g, w.stamp, w.resets, false, o.disc_pos, o.disc_vel)),
            _ => None,
        };
        if let Some(d) = disc {
            self.disc_key = self.disc_key.wrapping_add(0x10);
            self.t.queue_mailbox(PHYSICS, self.disc_key, &d);
        }
    }

    /// A grab or throw request (`SR15NetTouchOwnershipTransferReliable`).
    pub fn touch_request(&mut self, t: &Touch, stamp: u32) -> [u8; 0x30] {
        self.touch_seq = (self.touch_seq % 0xfffe) + 1;
        let me = self.handle();
        let (new_owner, believed, exclusive) = match t {
            Touch::Grab { believed } => (me, *believed, true),
            Touch::Release => (u32::MAX, me, false),
        };
        let mut r = [0u8; 0x30];
        r[0..4].copy_from_slice(&DISC_OBJECT_ID.to_le_bytes());
        r[4..6].copy_from_slice(&self.touch_seq.to_le_bytes());
        r[8..12].copy_from_slice(&me.to_le_bytes());
        r[0x0c..0x10].copy_from_slice(&new_owner.to_le_bytes());
        r[0x10..0x14].copy_from_slice(&believed.to_le_bytes());
        r[0x18..0x20].copy_from_slice(&[0xff; 8]);
        r[0x20..0x24].copy_from_slice(&stamp.to_le_bytes());
        r[0x28] = u8::from(exclusive);
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::replay::{decode_body, decode_pose};
    use crate::engine::bot_brain::{table, Skill};
    use crate::engine::bot_pose;

    #[test]
    fn the_games_skill_table_reads() {
        for l in LEVELS {
            assert!(table()[l].len() > 50, "{l}: {} values", table()[l].len());
        }
        let (e, h) = (Skill::of("very_easy"), Skill::of("very_hard"));
        assert!(e.max_throw < h.max_throw && e.shot_accuracy < h.shot_accuracy && e.regrab_delay > h.regrab_delay);
        assert_eq!(Skill::of("hard").max_throw, 14.0);
        assert_eq!(Skill::of("medium").goalie_reaction, 0.5);
    }

    #[test]
    fn levels_as_hosts_type_them() {
        assert_eq!(parse_level("Medium-Hard"), Some("medium_hard"));
        assert_eq!(parse_level("veryhard"), Some("very_hard"));
        assert_eq!(parse_level("1"), Some("very_easy"));
        assert_eq!(parse_level("7"), Some("very_hard"));
        assert_eq!(parse_level("8"), None);
        assert_eq!(parse_level("expert"), None);
    }

    #[test]
    fn records_decode_as_the_game_reads_them() {
        let ori = bot_pose::rot_world(&[0.0, 0.0, 0.0, 1.0], 1.0);
        let b = body_record(3, 1, 1234, [1.5, -2.25, 30.125], ori, [3.0, 0.5, -6.0]);
        assert_eq!((u16::from_le_bytes([b[0], b[1]]), u16::from_le_bytes([b[2], b[3]])), (3, 1));
        let d = decode_body(&b).expect("body");
        for k in 0..3 {
            assert!((d.pos[k] - [1.5, -2.25, 30.125][k]).abs() < 0.002, "{:?}", d.pos);
            assert!((d.vel[k] - [3.0, 0.5, -6.0][k]).abs() < 0.04, "{:?}", d.vel);
        }
        let dot: f32 = (0..4).map(|k| d.ori[k] * ori[k]).sum();
        assert!(dot.abs() > 0.999, "{:?} vs {ori:?}", d.ori);
        let lq = bot_pose::rot_world(&[0.3, 0.0, 0.0, 0.954], 0.4);
        let p = pose_record(3, 1, 1234, [ori, lq, ori], [0.0; 3], [-0.2, -0.5, 0.1], [0.3, -0.25, 0.35]);
        let q = decode_pose(&p).expect("pose");
        assert!((q.l_off[0] + 0.2).abs() < 0.002 && (q.r_off[2] - 0.35).abs() < 0.002, "{q:?}");
        let dot: f32 = (0..4).map(|k| q.body_ori[k] * ori[k]).sum();
        assert!(dot.abs() > 0.999);
        let n: f32 = lq.iter().map(|v| v * v).sum::<f32>().sqrt();
        let dot: f32 = (0..4).map(|k| q.l_ori[k] * lq[k] / n).sum();
        assert!(dot.abs() > 0.999, "the left hand's own rotation");
    }

    #[test]
    fn the_disc_in_a_bots_hand() {
        let d = disc_record(2, 0, 99, 5, true, [1.0, 2.0, -3.0], [0.0; 3]);
        assert_eq!(msg::disc_transform(&d), Some((2, 1000, 2000, -3000)));
        assert_eq!(d[24] & 0xf, 5);
        assert_eq!(d[25] & 0xf, 2, "in a hand");
        let f = disc_record(2, 0, 99, 5, false, [0.0; 3], [4.0, 0.0, 12.0]);
        assert_eq!(f[25] & 0xf, 0, "thrown");
        let v = msg::disc_velocity(&f).unwrap();
        assert!((v[2] - 12.0).abs() < 0.05);
    }

    #[test]
    fn a_bots_identity() {
        let e = entrant_state(0x1234, "Bot 1", 5, 3, 1);
        assert_eq!(u64::from_le_bytes(e[0..8].try_into().unwrap()), BOT_PLATFORM);
        assert_eq!(&e[0x62..0x68], &[5, 0, 3, 0, 1, 0], "slot, generation, team: a game draws it");
        assert!(String::from_utf8_lossy(&e[0x68..]).contains(r#""spawned":true"#));
        assert_eq!(u64::from_le_bytes(e[8..16].try_into().unwrap()), 0x1234);
        assert!(e[60..].starts_with(b"Bot 1\0"));
        assert_eq!(*e.last().unwrap(), 0, "the JSON ends the message");
        assert_eq!(u64::from_le_bytes(loadout(5)[0..8].try_into().unwrap()), 5);
    }

    #[test]
    fn commands() {
        assert!(command("bot add 2 orange hard").is_ok());
        assert!(command("bot add 2 purple").is_err());
        assert!(command("bot level all expert").is_err());
        let got = take(2);
        assert!(got.contains(&Cmd::Add { team: Some(1), level: "hard" }), "{got:?}");
        assert!(take(2).is_empty());
    }

    /// The joust: bots out of the tubes go for the disc at centre and ask
    /// for it in reach; every record stays sane.
    /// How far a rotation's up points up.
    fn up_y(q: [f32; 4]) -> f32 {
        let [x, y, z, w] = q;
        let _ = y;
        1.0 - 2.0 * (x * x + z * z) + 0.0 * w
    }

    #[test]
    fn bots_play() {
        let mut bots: Vec<Bot> = (0..4u16).map(|n| Bot::new(n + 1, format!("Bot {n}"), (n % 2) as u8, "hard", false).0).collect();
        for (n, b) in bots.iter_mut().enumerate() {
            b.slot = Some(n as u16);
            // Out of the tubes at a launch's speed: the joust.
            let a = if n % 2 == 0 { 1.0 } else { -1.0 };
            b.place([n as f32 * 0.3, 4.4, -a * 34.0], [0.0, -0.2, a * 9.0], true);
        }
        let start = Instant::now();
        let mut asked = false;
        for f in 0..(72 * 10) {
            let now = start + TICK * f;
            let players = bots.iter().map(|b| Other { slot: b.slot.unwrap(), team: b.team, pos: b.last.head, vel: b.last.vel }).collect();
            let w = World {
                stamp: f * 13_889,
                play: true,
                launch: false,
                disc: [0.0, 0.0, 0.0],
                disc_vel: [0.0; 3],
                // The joust as the session shows it: the server's disc at centre.
                holder: None,
                holder_handle: u32::MAX,
                holder_team: None,
                in_hand: true,
                granted: None,
                phase: 3,
                phase_t: 10.0,
                server_disc: true,
                resets: 0,
                players,
                map: msg::LEVEL_ARENA,
            };
            for b in &mut bots {
                b.next_tick = now;
                if let Some(Touch::Grab { .. }) = b.tick(&w, now) {
                    asked = true;
                }
                assert!(b.last.head.iter().chain(&b.last.vel).all(|v| v.is_finite()), "{:?}", b.last.head);
                assert!(b.last.lq.iter().chain(&b.last.rq).all(|v| v.is_finite()));
                // What goes out, read as a game reads it: heads up, the body upright.
                let mut out = Vec::new();
                b.t.flush(&mut out);
                for pkt in &out {
                    for rec in pkt.windows(64).filter(|r| r[4..8] == [0x8e, 0xc2, 0x1d, 0x00] && r[0..2] == b.slot.unwrap().to_le_bytes()) {
                        if let Some(body) = decode_body(rec) {
                            let up = up_y(body.ori);
                            assert!(up > 0.3, "a bot's head points down: up.y {up}, ori {:?}", body.ori);
                        }
                    }
                }
            }
        }
        assert!(asked, "someone went for the loose disc: {:?}", bots.iter().map(|b| b.last.head).collect::<Vec<_>>());
    }
}

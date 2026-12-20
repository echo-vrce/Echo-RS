//! The session's arena bots (see `bot.rs`): adding and removing them, a
//! bot's seat for a joining player, the public fill, and each frame's pump
//! (the server's packets to them, their play, their packets in).

use super::*;
use crate::engine::bot::{self, Bot, Cmd, Fill, Other, Touch, World};

/// The farthest a bot's grab may be from its head: an arm and the grab.
const BOT_GRAB_FROM_HEAD: f32 = 1.05;

/// Public fill: a team short for `bot::fill_wait()` gets a bot; a bot too
/// many leaves after this long (a player who just left may be back).
const FILL_EXTRA_WAIT: Duration = Duration::from_secs(3);
const FILL_EVERY: Duration = Duration::from_millis(500);

impl Session {
    /// Bots play arena matches only (public and private).
    pub fn bots_allowed(&self) -> bool {
        self.arena_level && self.combat.is_none() && !self.social
    }

    fn joined_on(&self, team: u8, bots: Option<bool>) -> usize {
        self.peers.values().filter(|p| p.stage == Stage::Joined && p.team == team && bots.is_none_or(|b| p.bot == b)).count()
    }

    /// A team's players, bots still joining included.
    fn team_size(&self, team: u8) -> usize {
        self.joined_on(team, None) + self.bots.iter().filter(|b| b.team == team && self.peers.get(&b.addr).is_some_and(|p| p.stage != Stage::Joined)).count()
    }

    /// A host's command for this game server.
    pub fn bot_command(&mut self, c: Cmd) {
        match c {
            Cmd::Add { team, level } => match self.add_bot(team, level, false) {
                Ok(what) => info!(instance = self.instance, "{what}"),
                Err(why) => warn!(instance = self.instance, "bot add: {why}"),
            },
            Cmd::Remove { team } => {
                let gone: Vec<SocketAddr> = match team {
                    None => self.bots.iter().map(|b| b.addr).collect(),
                    Some(t) => self.bots.iter().rev().filter(|b| b.team == t).map(|b| b.addr).take(1).collect(),
                };
                for a in &gone {
                    self.remove_bot(*a, "the host removed it");
                }
                if gone.is_empty() {
                    info!(instance = self.instance, ?team, "bot remove: no bot to remove");
                }
            }
            Cmd::Level { team, level } => {
                let mut n = 0;
                for b in self.bots.iter_mut().filter(|b| team.is_none_or(|t| b.team == t)) {
                    b.set_level(level);
                    n += 1;
                }
                info!(instance = self.instance, ?team, level, bots = n, "bots now play at this level");
            }
        }
    }

    /// A bot on `team` (None: the smaller team).
    pub fn add_bot(&mut self, team: Option<u8>, level: &'static str, auto: bool) -> Result<String, String> {
        if !self.bots_allowed() {
            return Err("bots play arena matches only".into());
        }
        if self.close_at.is_some() {
            return Err("the match is over".into());
        }
        if !self.peers.values().any(|p| !p.bot) {
            return Err("nobody is in this match".into());
        }
        let (b, o) = (self.team_size(TEAM_BLUE), self.team_size(TEAM_ORANGE));
        let team = team.unwrap_or(if b <= o { TEAM_BLUE } else { TEAM_ORANGE });
        if self.team_size(team) >= max_per_team() {
            return Err(format!("team {} is full", if team == TEAM_BLUE { "blue" } else { "orange" }));
        }
        self.bot_count = self.bot_count.wrapping_add(1).max(1);
        let n = self.bot_count;
        let (mut bot, server_end) = Bot::new(n, format!("Bot {n}"), team, level, auto);
        let mut peer = Peer::new(server_end);
        peer.bot = true;
        self.peers.insert(bot.addr, peer);
        // As a game joins: connect, then the join request.
        bot.t.queue_reliable(CONNECT, &[0; 16]);
        let mut join = [0u8; 64];
        join[17..33].copy_from_slice(Uuid::new_v4().as_bytes());
        join[37..41].copy_from_slice(&u32::from(team).to_le_bytes());
        bot.t.queue_reliable(JOIN_REQUEST, &join);
        let what = format!("{} added to {} at {level}{}", bot.name, if team == TEAM_BLUE { "blue" } else { "orange" }, if auto { " (fill)" } else { "" });
        self.bots.push(bot);
        Ok(what)
    }

    pub(super) fn remove_bot(&mut self, addr: SocketAddr, why: &str) {
        let name = self.bots.iter().find(|b| b.addr == addr).map(|b| b.name.clone()).unwrap_or_default();
        self.drop_peer(addr, None);
        self.bots.retain(|b| b.addr != addr);
        info!(instance = self.instance, bot = %name, why, "bot left");
    }

    /// A joining player whose team is full of bots takes one's seat: true
    /// when a bot left for them (the team is then worked out again).
    pub(super) fn make_room_for(&mut self, addr: SocketAddr, b: usize, o: usize) -> bool {
        if self.bots.is_empty() {
            return false;
        }
        let Some(p) = self.peers.get(&addr) else { return false };
        if matches!(p.requested_team, Some(TEAM_SPECTATOR | TEAM_MODERATOR)) {
            return false;
        }
        let full = |n: usize| n >= max_per_team();
        let has_bot = |t: u8| self.bots.iter().any(|x| x.team == t && x.slot.is_some());
        let n = |t: u8| if t == TEAM_BLUE { b } else { o };
        let from = match p.requested_team {
            Some(t @ (TEAM_BLUE | TEAM_ORANGE)) if !full(n(t)) => return false,
            Some(t @ (TEAM_BLUE | TEAM_ORANGE)) if has_bot(t) => t,
            _ if full(b) && full(o) => {
                if has_bot(TEAM_BLUE) && (!has_bot(TEAM_ORANGE) || b >= o) {
                    TEAM_BLUE
                } else if has_bot(TEAM_ORANGE) {
                    TEAM_ORANGE
                } else {
                    return false;
                }
            }
            _ => return false,
        };
        // A fill bot first, the newest.
        let Some(seat) = self.bots.iter().rev().filter(|x| x.team == from && x.slot.is_some()).max_by_key(|x| x.auto).map(|x| x.addr) else {
            return false;
        };
        self.remove_bot(seat, "its seat went to a joining player");
        true
    }

    /// The arena as the bots see it now.
    fn bot_world(&self) -> World {
        let a = &self.arena;
        let stamp = ((self.started.elapsed().as_micros() as u64 + DISC_STAMP_LEAD_US) & 0xffff_ffff) as u32;
        let handle = if a.granted != u32::MAX { a.granted } else { a.disc_owner };
        let holder = (!a.server_disc && handle != u32::MAX).then_some((handle & 0xffff) as u16);
        let m = |p: (i32, i32, i32)| [p.0 as f32 / 1000.0, p.1 as f32 / 1000.0, p.2 as f32 / 1000.0];
        let (disc, disc_vel) = if a.server_disc {
            match a.sim {
                Some((p, v)) => (p, v),
                None => (m(a.server_disc_pos()), [0.0; 3]),
            }
        } else {
            let pos = a.disc_at.map(|d| [d[0] as f32 / 1000.0, d[1] as f32 / 1000.0, d[2] as f32 / 1000.0]).unwrap_or_else(|| m(a.server_disc_pos()));
            (pos, a.holder_state.as_deref().and_then(msg::disc_velocity).unwrap_or([0.0; 3]))
        };
        let in_hand = a.holder_state.as_ref().is_none_or(|f| f.len() == 64 && f[25] & 0xf == 2);
        let holder_team = holder.and_then(|s| self.slot_addr.get(usize::from(s)).copied().flatten()).and_then(|ad| self.peers.get(&ad)).map(|p| p.team);
        let players = self
            .peers
            .values()
            .filter(|p| p.stage == Stage::Joined && matches!(p.team, TEAM_BLUE | TEAM_ORANGE))
            .filter_map(|p| {
                let b = super::super::replay::decode_body(p.tape_body.as_ref()?)?;
                Some(Other { slot: p.slot? as u16, team: p.team, pos: b.pos, vel: b.vel })
            })
            .collect();
        World {
            stamp,
            play: a.disc_free(),
            launch: matches!(a.phase, Phase::Countdown | Phase::Launch),
            disc,
            disc_vel,
            holder,
            holder_handle: if holder.is_some() { handle } else { u32::MAX },
            holder_team,
            in_hand,
            granted: (a.granted != u32::MAX && !a.server_disc && !a.let_go).then_some((a.granted & 0xffff) as u16),
            phase: match a.phase {
                Phase::Waiting => 0,
                Phase::Countdown => 1,
                Phase::Launch => 2,
                Phase::Playing => 3,
                Phase::Goal => 4,
                Phase::Over => 5,
            },
            phase_t: self.bot_phase.map_or(0.0, |(_, t)| t.elapsed().as_secs_f32()),
            server_disc: a.server_disc,
            resets: (a.disc_resets & 0xf) as u8,
            players,
            map: self.info.level,
        }
    }

    /// Each pass of the game server: host commands, the server's packets
    /// to the bots, the fill, the bots' play and their packets in.
    pub fn pump_bots(&mut self) {
        for c in bot::take(self.instance) {
            self.bot_command(c);
        }
        let now = Instant::now();
        if self.bots_allowed() && self.fill_checked.is_none_or(|t| now.duration_since(t) >= FILL_EVERY) {
            self.fill_checked = Some(now);
            self.fill_bots(now);
        }
        if self.bots.is_empty() {
            return;
        }
        // Nobody real left: the bots go too (the session can end).
        if !self.peers.values().any(|p| !p.bot) {
            for a in self.bots.iter().map(|b| b.addr).collect::<Vec<_>>() {
                self.remove_bot(a, "no players left");
            }
            return;
        }
        // The server's packets to them: taken in (acks), never sent.
        let mut bots = std::mem::take(&mut self.bots);
        let mut heard = vec![false; bots.len()];
        self.udp_out.retain(|(a, d)| {
            if !bot::is_bot_addr(a) {
                return true;
            }
            if let Some(i) = bots.iter().position(|b| b.addr == *a) {
                let _ = bots[i].t.receive(d);
                heard[i] = true;
            }
            false
        });
        let now_phase = self.arena.phase;
        if self.bot_phase.is_none_or(|(p, _)| p != now_phase) {
            self.bot_phase = Some((now_phase, Instant::now()));
        }
        let world = self.bot_world();
        let mut sent: Vec<(SocketAddr, Vec<Vec<u8>>)> = Vec::new();
        for (i, b) in bots.iter_mut().enumerate() {
            let Some(p) = self.peers.get(&b.addr) else { continue };
            if p.stage == Stage::Joined && !b.announced {
                // Joined: who it is, its loadout and gear, as a game sends them.
                let slot = p.slot.unwrap_or(0) as u16;
                b.slot = Some(slot);
                b.generation = p.genidx;
                b.team = p.team;
                // In a game's own order once loaded: loadout, gear, jersey
                // number, then its entrant state as spawned.
                let e = bot::entrant_state(b.account, &b.name, slot, p.genidx, p.team);
                b.t.queue_reliable(LOADOUT_RESPONSE, &bot::loadout(slot));
                b.t.queue_reliable(EQUIPMENT, &bot::equipment());
                let mut number = u64::from(slot).to_le_bytes().to_vec();
                number.extend_from_slice(&1u32.to_le_bytes());
                b.t.queue_reliable(LOADOUT_NUMBER, &number);
                b.t.queue_reliable(ENTRANT_STATE, &e);
                b.announced = true;
            }
            let mut ticked = false;
            if b.announced && b.due(now) {
                ticked = true;
                if b.log_due(now) {
                    debug!(bot = %b.name, level = b.level, doing = b.doing(), head = ?b.head().map(|x| (x * 10.0).round() / 10.0), disc = ?world.disc.map(|x| (x * 10.0).round() / 10.0), holder = ?world.holder, in_hand = world.in_hand, play = world.play, launch = world.launch, server_disc = world.server_disc, "bot");
                }
                let before = b.head();
                let t = b.tick(&world, now);
                let after = b.head();
                if world.play && after[2].abs() < 40.0 && super::super::walls::solid(self.info.level).is_some_and(|w| w.blocked(before, after, 0.0)) {
                    warn!(bot = %b.name, doing = b.doing(), ?before, ?after, "bot went through a wall");
                }
                if let Some(t) = t {
                    // A grab only from arm's reach (0.8 m) plus the game's 0.25 m.
                    let h = b.head();
                    let far = ((world.disc[0] - h[0]).powi(2) + (world.disc[1] - h[1]).powi(2) + (world.disc[2] - h[2]).powi(2)).sqrt();
                    if t != Touch::Release && far > BOT_GRAB_FROM_HEAD {
                        debug!(bot = %b.name, far_m = far, "bot grab refused: the disc is out of reach");
                    } else {
                        let r = b.touch_request(&t, world.stamp);
                        b.t.queue_reliable(TOUCH_XFER_RELIABLE, &r);
                        if t != Touch::Release {
                            debug!(bot = %b.name, far_m = far, "bot asks for the disc");
                        }
                    }
                }
            }
            if ticked || heard[i] || !b.announced {
                let mut pkts = Vec::new();
                b.t.flush(&mut pkts);
                if !pkts.is_empty() {
                    sent.push((b.addr, pkts));
                }
            }
        }
        // Bots removed meanwhile (a seat given away) stay out.
        bots.retain(|b| self.peers.contains_key(&b.addr));
        bots.append(&mut self.bots);
        self.bots = bots;
        for (a, pkts) in sent {
            for d in pkts {
                self.on_packet(a, &d);
            }
        }
    }

    /// Public arena: the short team topped up with bots (`bot fill`), and a
    /// fill bot too many taken away again.
    fn fill_bots(&mut self, now: Instant) {
        let (mode, level) = bot::fill();
        if self.arena.private || self.close_at.is_some() || self.arena.phase == Phase::Over {
            self.fill_short_since = None;
            self.fill_extra_since = None;
            return;
        }
        if mode == Fill::Off {
            for a in self.bots.iter().filter(|b| b.auto).map(|b| b.addr).collect::<Vec<_>>() {
                self.remove_bot(a, "fill turned off");
            }
            return;
        }
        let hb = self.joined_on(TEAM_BLUE, Some(false));
        let ho = self.joined_on(TEAM_ORANGE, Some(false));
        let connecting = self.peers.values().any(|p| !p.bot && p.stage != Stage::Joined);
        // Full fills for anyone watching too (a spectator sees a whole
        // match of bots); the other modes even up players' teams.
        let watching = self.peers.values().any(|p| !p.bot && p.stage == Stage::Joined);
        if hb + ho == 0 && !(mode == Fill::Full && watching) {
            self.fill_short_since = None;
            return;
        }
        let target = match mode {
            Fill::Full => bot::fill_team().unwrap_or(max_per_team()),
            _ => hb.max(ho),
        }
        .min(max_per_team());
        let have_of = |t: u8| self.team_size(t);
        let have = [have_of(TEAM_BLUE), have_of(TEAM_ORANGE)];
        let auto_on = [TEAM_BLUE, TEAM_ORANGE].map(|t| self.bots.iter().any(|b| b.auto && b.team == t));
        let short = [TEAM_BLUE, TEAM_ORANGE].into_iter().filter(|t| have[usize::from(*t)] < target).min_by_key(|t| have[usize::from(*t)]);
        match short {
            Some(t) if !connecting => {
                let since = *self.fill_short_since.get_or_insert(now);
                if now.duration_since(since) >= bot::fill_wait() {
                    self.fill_short_since = None;
                    match self.add_bot(Some(t), level, true) {
                        Ok(what) => info!(instance = self.instance, blue = hb, orange = ho, "{what}"),
                        Err(why) => debug!(instance = self.instance, "fill: {why}"),
                    }
                }
            }
            _ => self.fill_short_since = None,
        }
        let extra = [TEAM_BLUE, TEAM_ORANGE].into_iter().find(|t| have[usize::from(*t)] > target && auto_on[usize::from(*t)]);
        match extra {
            Some(t) => {
                let since = *self.fill_extra_since.get_or_insert(now);
                if now.duration_since(since) >= FILL_EXTRA_WAIT {
                    self.fill_extra_since = None;
                    if let Some(a) = self.bots.iter().rev().find(|b| b.auto && b.team == t).map(|b| b.addr) {
                        self.remove_bot(a, "the teams are even without it");
                    }
                }
            }
            None => self.fill_extra_since = None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::server_mute_tests::joined_peer;
    use super::*;

    fn public_arena_with_player() -> (Session, SocketAddr) {
        let mut s = Session::new(SessionInfo { lobby: Uuid::nil(), mode: 0, level: msg::LEVEL_ARENA }, 1);
        let a: SocketAddr = "10.0.3.1:1".parse().unwrap();
        let mut p = joined_peer(Uuid::from_u128(1));
        p.team = TEAM_BLUE;
        p.slot = Some(0);
        p.xpid = Some([4, 77]);
        s.slot_addr[0] = Some(a);
        s.peers.insert(a, p);
        (s, a)
    }

    fn pump(s: &mut Session, times: usize) {
        for _ in 0..times {
            s.pump_bots();
            s.flush_reliable();
            s.server_frame();
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    #[test]
    fn a_bot_joins_without_the_backend_and_plays() {
        let (mut s, _) = public_arena_with_player();
        s.add_bot(Some(TEAM_ORANGE), "hard", false).expect("added");
        pump(&mut s, 6);
        let bot = s.bots[0].addr;
        let p = &s.peers[&bot];
        assert_eq!(p.stage, Stage::Joined);
        assert_eq!(p.team, TEAM_ORANGE);
        assert_eq!(p.xpid, Some([bot::BOT_PLATFORM, s.bots[0].account]), "its entrant state came in");
        assert!(p.loadout.is_some() && p.equipment.is_some(), "loadout and gear");
        assert!(p.tape_body.is_some() && p.tape_pose.is_some(), "its body and pose come in every frame");
        assert!(
            !s.fleet_out.iter().any(|e| matches!(e.message, Some(Em::LobbyEntrantConnected(_)) | Some(Em::GameServerSaveLoadout(_)))),
            "nothing about a bot goes to the backend"
        );
        assert_eq!(s.player_count(), 1, "bots aren't counted as players");
        // A level change mid-match.
        s.bot_command(Cmd::Level { team: None, level: "very_easy" });
        assert_eq!(s.bots[0].level, "very_easy");
        assert_eq!(crate::engine::bot_brain::Skill::of(s.bots[0].level).max_throw, 4.0);
    }

    #[test]
    fn a_joining_player_takes_a_bots_seat() {
        let (mut s, _) = public_arena_with_player();
        for _ in 0..max_per_team() {
            s.add_bot(Some(TEAM_ORANGE), "medium", false).expect("added");
        }
        assert!(s.add_bot(Some(TEAM_ORANGE), "medium", false).is_err(), "orange is full");
        pump(&mut s, 4);
        assert_eq!(s.joined_on(TEAM_ORANGE, Some(true)), max_per_team());
        let new: SocketAddr = "10.0.3.9:1".parse().unwrap();
        let mut p = joined_peer(Uuid::from_u128(9));
        p.stage = Stage::AwaitingAccept;
        p.requested_team = Some(TEAM_ORANGE);
        s.peers.insert(new, p);
        s.assign_team(new);
        assert_eq!(s.peers[&new].team, TEAM_ORANGE, "the team the matchmaker gave");
        assert_eq!(s.bots.len(), max_per_team() - 1, "one bot gave its seat");
        assert!(!s.fleet_out.iter().any(|e| matches!(e.message, Some(Em::LobbyEntrantRemoved(_)))), "the backend never knew the bot");
    }

    #[test]
    fn public_fill_and_the_end_of_the_bots() {
        let (mut s, human) = public_arena_with_player();
        s.pump_bots();
        assert!(s.bots.is_empty(), "the fill waits first");
        s.fill_short_since = Some(Instant::now() - bot::fill_wait());
        s.fill_checked = None;
        s.pump_bots();
        assert_eq!(s.bots.len(), 1, "1v0: a bot for orange");
        assert_eq!(s.bots[0].team, TEAM_ORANGE);
        assert!(s.bots[0].auto);
        // The player leaves: the bots go too.
        s.drop_peer(human, None);
        s.pump_bots();
        assert!(s.bots.is_empty() && s.peers.is_empty());
    }
}

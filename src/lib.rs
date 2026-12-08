use mod_api::{self, BlockState, BlockUpdateFlags, Flow, Hooks, LevelRef, ServerChatEvent, ServerHost, ServerTickEvent};
use std::sync::Mutex;

const LETTERS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ";
const ROUND_TICKS: u32 = 60 * 20;
const COUNTDOWN_TICKS: u32 = 10 * 20;
const RESTORE_TICKS: u32 = 10 * 20;
const ROLLS: u32 = 15;
const ROLL_EVERY: u32 = 2;
const CHUNK_RADIUS: i32 = 1;
const HEIGHT_MARGIN: i32 = 2;

struct Job {
    level: LevelRef,
    chunks: Vec<(i32, i32, i32)>,
    min_y: i32,
    y: i32,
    ci: usize,
    x: i32,
    z: i32,
}

enum Phase {
    Idle,
    Spinning { rolls: u32, tick: u32 },
    Countdown { ticks: u32 },
    Destroying(Job),
    Waiting { ticks: u32, level: LevelRef },
    Restoring { index: usize, level: LevelRef },
}

struct State {
    enabled: bool,
    phase: Phase,
    idle_ticks: u32,
    letter: char,
    rng: u64,
    weights: Vec<(char, f64)>,
    destroyed: Vec<([i32; 3], BlockState)>,
}

struct Mod {
    state: Mutex<State>,
}

impl Default for Mod {
    fn default() -> Self {
        Mod {
            state: Mutex::new(State {
                enabled: false,
                phase: Phase::Idle,
                idle_ticks: 0,
                letter: 'A',
                rng: 0x9E3779B97F4A7C15,
                weights: Vec::new(),
                destroyed: Vec::new(),
            }),
        }
    }
}

fn bar(host: &mut dyn ServerHost, text: &str) {
    host.run_command(&format!("title @a actionbar {{\"text\":\"{text}\"}}"));
}

fn roll(rng: &mut u64) -> char {
    *rng ^= *rng << 13;
    *rng ^= *rng >> 7;
    *rng ^= *rng << 17;
    LETTERS[(*rng % LETTERS.len() as u64) as usize] as char
}

fn initials(path: &str) -> [bool; 26] {
    let mut seen = [false; 26];
    for w in path.split(|c: char| c == '_' || c == '-' || c.is_whitespace()) {
        if let Some(c) = w.chars().next() {
            let c = c.to_ascii_uppercase();
            if c.is_ascii_uppercase() {
                seen[(c as u8 - b'A') as usize] = true;
            }
        }
    }
    seen
}

fn keeps(name: &str, letter: char) -> bool {
    let path = name.rsplit(':').next().unwrap_or(name);
    initials(path)[(letter as u8 - b'A') as usize]
}

fn weights(host: &mut dyn ServerHost) -> Vec<(char, f64)> {
    let mut counts = [0u32; 26];
    if let Some(ids) = host.registry_entries("minecraft:block") {
        for id in ids {
            let name = id.to_string();
            let path = name.rsplit(':').next().unwrap_or("");
            for (i, hit) in initials(path).iter().enumerate() {
                if *hit {
                    counts[i] += 1;
                }
            }
        }
    }
    counts
        .iter()
        .enumerate()
        .filter(|(_, c)| **c >= 10)
        .map(|(i, c)| ((b'A' + i as u8) as char, (*c as f64) * (*c as f64)))
        .collect()
}

fn pick(weights: &[(char, f64)], rng: &mut u64) -> char {
    let total: f64 = weights.iter().map(|w| w.1).sum();
    if total <= 0.0 {
        return roll(rng);
    }
    *rng ^= *rng << 13;
    *rng ^= *rng >> 7;
    *rng ^= *rng << 17;
    let mut r = (*rng % 1_000_000) as f64 / 1_000_000.0 * total;
    for (c, w) in weights {
        if r < *w {
            return *c;
        }
        r -= *w;
    }
    weights[weights.len() - 1].0
}

fn collect(host: &mut dyn ServerHost) -> Option<(LevelRef, Vec<(i32, i32, i32)>)> {
    let players = host.players().server_players();
    let mut level = None;
    let mut chunks: Vec<(i32, i32, i32)> = Vec::new();
    for p in players {
        let entity = p.entity();
        let Some(pos) = host.entity_block_position(entity) else { continue };
        if level.is_none() {
            level = host.entity_level(entity);
        }
        let start = pos[1] + HEIGHT_MARGIN;
        let (cx, cz) = (pos[0] >> 4, pos[2] >> 4);
        for dx in -CHUNK_RADIUS..=CHUNK_RADIUS {
            for dz in -CHUNK_RADIUS..=CHUNK_RADIUS {
                match chunks.iter_mut().find(|c| c.0 == cx + dx && c.1 == cz + dz) {
                    Some(c) => c.2 = c.2.max(start),
                    None => chunks.push((cx + dx, cz + dz, start)),
                }
            }
        }
    }
    Some((level?, chunks))
}

impl Mod {
    fn step(&self, host: &mut dyn ServerHost) {
        let mut s = self.state.lock().unwrap();
        let phase = std::mem::replace(&mut s.phase, Phase::Idle);
        s.phase = match phase {
            Phase::Idle => {
                if s.enabled {
                    s.idle_ticks += 1;
                    if s.idle_ticks >= ROUND_TICKS {
                        s.idle_ticks = 0;
                        Phase::Spinning { rolls: ROLLS, tick: 0 }
                    } else {
                        Phase::Idle
                    }
                } else {
                    Phase::Idle
                }
            }
            Phase::Spinning { rolls, tick } => {
                if tick % ROLL_EVERY == 0 {
                    if rolls == 1 {
                        if s.weights.is_empty() {
                            s.weights = weights(host);
                        }
                        let w = s.weights.clone();
                        s.letter = pick(&w, &mut s.rng);
                    } else {
                        s.letter = roll(&mut s.rng);
                    }
                    let shown = s.letter;
                    bar(host, &format!("Spinning... {shown}"));
                    if rolls == 1 {
                        Phase::Countdown { ticks: COUNTDOWN_TICKS }
                    } else {
                        Phase::Spinning { rolls: rolls - 1, tick: tick + 1 }
                    }
                } else {
                    Phase::Spinning { rolls, tick: tick + 1 }
                }
            }
            Phase::Countdown { ticks } => {
                if ticks % 20 == 0 {
                    let letter = s.letter;
                    bar(host, &format!("{letter}  Gone in {}s", ticks / 20));
                }
                if ticks > 0 {
                    Phase::Countdown { ticks: ticks - 1 }
                } else {
                    match collect(host) {
                        Some((level, chunks)) if !chunks.is_empty() => {
                            let top = chunks.iter().map(|c| c.2).max().unwrap_or(0);
                            s.destroyed.clear();
                            Phase::Destroying(Job {
                                level,
                                chunks,
                                min_y: host.min_y(),
                                y: top,
                                ci: 0,
                                x: 0,
                                z: 0,
                            })
                        }
                        _ => Phase::Idle,
                    }
                }
            }
            Phase::Destroying(mut job) => {
                let letter = s.letter;
                let mut done = false;
                let mut work = 0u32;
                'outer: loop {
                    if job.y < job.min_y {
                        done = true;
                        break;
                    }
                    while job.ci < job.chunks.len() {
                        let (cx, cz, start) = job.chunks[job.ci];
                        if job.y <= start {
                            while job.x < 16 {
                                while job.z < 16 {
                                    let pos = [cx * 16 + job.x, job.y, cz * 16 + job.z];
                                    job.z += 1;
                                    work += 1;
                                    if let Some(state) = host.block_state(pos) {
                                        let name = host.state_block(state).map(|n| n.to_owned());
                                        let has_entity = host.block_state_block_entity_type(state).is_some();
                                        if let Some(name) = name {
                                            let air = name.ends_with("air");
                                            if !air && !has_entity && !keeps(&name, letter) {
                                                if host.level_remove_block(job.level, pos, false) {
                                                    s.destroyed.push((pos, state));
                                                }
                                            }
                                        }
                                    }
                                    if work % 256 == 0 && !host.server_has_time() {
                                        break 'outer;
                                    }
                                }
                                job.z = 0;
                                job.x += 1;
                            }
                            job.x = 0;
                        }
                        job.ci += 1;
                    }
                    job.ci = 0;
                    job.y -= 1;
                }
                if done {
                    Phase::Waiting { ticks: RESTORE_TICKS, level: job.level }
                } else {
                    Phase::Destroying(job)
                }
            }
            Phase::Waiting { ticks, level } => {
                if ticks > 0 {
                    Phase::Waiting { ticks: ticks - 1, level }
                } else {
                    let index = s.destroyed.len();
                    Phase::Restoring { index, level }
                }
            }
            Phase::Restoring { mut index, level } => {
                let mut work = 0u32;
                while index > 0 {
                    index -= 1;
                    let (pos, state) = s.destroyed[index];
                    let _ = host.level_set_block(level, pos, state, BlockUpdateFlags::CLIENTS);
                    work += 1;
                    if work % 256 == 0 && !host.server_has_time() {
                        break;
                    }
                }
                if index == 0 {
                    s.destroyed.clear();
                    Phase::Idle
                } else {
                    Phase::Restoring { index, level }
                }
            }
        };
    }
}

#[mod_api::horizon_mod]
impl Hooks for Mod {
    fn server_chat(&self, host: &mut dyn ServerHost, event: &mut ServerChatEvent<'_>) -> Flow {
        let text = event.raw_text.trim();
        if text == "!sotl start" {
            self.state.lock().unwrap().enabled = true;
            bar(host, "Stand On The Letter: started");
        } else if text == "!sotl stop" {
            self.state.lock().unwrap().enabled = false;
            bar(host, "Stand On The Letter: stopped");
        }
        Flow::Continue
    }

    fn server_tick(&self, host: &mut dyn ServerHost, _event: &mut ServerTickEvent<'_>) {
        self.step(host);
    }
}

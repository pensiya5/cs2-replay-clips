//! Identify CS2 replay deaths from the two team rosters and corroborate the kill feed.
mod feed;
mod glyphs;
mod roster;

use std::{
    collections::{HashMap, VecDeque},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::{
    params::{DetectorParams, ProgressStage},
    video::{frames::render_top_rgb24, webm::Video},
};
use serde_json::{Value, json};

use feed::{KillFeed, subject_kills};
use roster::{Roster, calibrate};

const CALIBRATION_BUFFER_SECONDS: f64 = 20.0;

type Pixel = [i16; 3];

struct Top<'a> {
    rgb: &'a [u8],
    width: usize,
    height: usize,
    full_height: usize,
}

impl Top<'_> {
    fn pixel(&self, y: isize, x: isize) -> Pixel {
        let y = y.clamp(0, self.height as isize - 1) as usize;
        let x = x.clamp(0, self.width as isize - 1) as usize;
        let index = (y * self.width + x) * 3;
        std::array::from_fn(|channel| i16::from(self.rgb[index + channel]))
    }
}

fn rounded(value: f64) -> isize {
    value.round_ties_even() as isize
}

fn delta(a: Pixel, b: Pixel) -> i16 {
    (0..3).map(|i| (a[i] - b[i]).abs()).max().unwrap_or(0)
}

fn spread(pixel: Pixel) -> i16 {
    pixel.into_iter().max().unwrap() - pixel.into_iter().min().unwrap()
}

fn white(pixel: Pixel) -> bool {
    pixel.into_iter().all(|c| c > 192) && spread(pixel) < 45
}

fn dice(rows: &[u128], expected: &[u128], pixels: u32) -> f64 {
    let overlap: u32 = rows
        .iter()
        .zip(expected)
        .map(|(a, b)| (a & b).count_ones())
        .sum();
    let total = pixels + rows.iter().map(|r| r.count_ones()).sum::<u32>();
    if total == 0 {
        0.0
    } else {
        f64::from(2 * overlap) / f64::from(total)
    }
}

#[derive(Clone, Copy, Default)]
struct Player {
    alive: bool,
    seen: u8,
    missing_since: Option<f64>,
    evidence: f64,
    name: Option<&'static str>,
    next_name_check: f64,
}

struct Tracker {
    fps: f64,
    confirm_sec: f64,
    roster: Roster,
    players: [Player; 10],
    last_clock: Option<(f64, i32)>,
    highlighted: HashMap<(usize, &'static str), f64>,
    feed: KillFeed,
}

impl Tracker {
    fn new(roster: Roster, fps: f64, confirm_sec: f64) -> Self {
        Self {
            fps,
            confirm_sec,
            feed: KillFeed::new(roster.pitch(), fps),
            roster,
            players: [Player::default(); 10],
            last_clock: None,
            highlighted: HashMap::new(),
        }
    }

    fn reset(&mut self) {
        self.players.fill(Player::default());
        self.highlighted.clear();
        self.feed.rows.clear();
    }

    fn observe(&mut self, time: f64, top: &Top<'_>, events: &mut Vec<(f64, Value)>) {
        let (hp, border) = self.roster.observe(top);
        let visible: [bool; 10] = std::array::from_fn(|i| hp[i] || border[i]);
        if !visible.into_iter().any(|v| v) {
            self.reset();
            self.last_clock = None;
            return;
        }

        if let Some(clock) = self.roster.clock(top) {
            if let Some((last_time, last_clock)) = self.last_clock {
                let elapsed = time - last_time;
                if elapsed <= 2.0
                    && !(-2.0..=elapsed + 2.0).contains(&f64::from(last_clock - clock))
                {
                    self.reset();
                }
            }
            self.last_clock = Some((time, clock));
        } else if self
            .last_clock
            .is_some_and(|(last, _)| time - last <= 1.25 / self.fps)
        {
            let dropped: Vec<_> = self
                .players
                .iter()
                .enumerate()
                .filter_map(|(i, p)| {
                    (p.alive && p.missing_since.is_none() && !visible[i]).then_some(i)
                })
                .collect();
            if dropped.len() >= 3 && dropped[0] < 5 && dropped[dropped.len() - 1] >= 5 {
                for i in dropped {
                    self.players[i] = Player::default();
                }
            }
        }
        if (0..10)
            .filter(|&i| hp[i] && border[i] && !self.players[i].alive)
            .count()
            >= 2
        {
            self.players.fill(Player::default());
            self.feed.rows.clear();
        }
        self.highlighted = subject_kills(top, self.roster.pitch())
            .into_iter()
            .map(|key| (key, self.highlighted.get(&key).copied().unwrap_or(time)))
            .collect();
        self.feed.observe(top, time);

        for (slot, player) in self.players.iter_mut().enumerate() {
            if visible[slot] {
                player.missing_since = None;
                if !player.alive {
                    player.seen += 1;
                    player.alive = player.seen >= 2 || (hp[slot] && border[slot]);
                }
                if player.alive {
                    player.evidence = if hp[slot] && border[slot] { 0.96 } else { 0.85 };
                    if (player.name.is_none() || time >= player.next_name_check)
                        && let Some(name) = self.roster.name(top, slot)
                    {
                        player.name = Some(name);
                        player.next_name_check = time + 1.5;
                    }
                }
                continue;
            }
            player.seen = 0;
            if !player.alive {
                continue;
            }
            let missing = match player.missing_since {
                Some(missing) => missing,
                None => {
                    if self.confirm_sec <= 0.0 {
                        time
                    } else {
                        player.missing_since = Some(time);
                        continue;
                    }
                }
            };
            if time - missing < self.confirm_sec {
                continue;
            }
            let side = if slot < 5 { "left" } else { "right" };
            let mut event = json!({
                "t": (missing * 1000.0).round_ties_even() / 1000.0,
                "victim_slot": format!("{side}_{}", slot % 5 + 1),
                "confidence": player.evidence,
                "killer": "не определён",
            });
            if let Some(name) = player.name {
                event["victim"] = json!(name);
                let key = (slot / 5, name);
                let earliest = missing - 1.0 / self.fps - 1e-6;
                let verified = self
                    .highlighted
                    .get(&key)
                    .is_some_and(|&seen| seen >= earliest);
                if verified {
                    event["killer"] = json!("The Subject");
                } else if let Some((killer_side, killer)) = self
                    .feed
                    .rows
                    .get(&key)
                    .filter(|row| {
                        row.first_seen >= earliest && time - row.last_seen <= self.feed.sample_gap
                    })
                    .and_then(|row| row.killer)
                {
                    event["killer"] = json!(killer);
                    if let Some(side) = killer_side {
                        event["killer_side"] = json!(if side == 0 { "left" } else { "right" });
                    }
                }
            }
            events.push((missing, event));
            *player = Player::default();
        }
    }
}

pub fn detect(path: &Path, start: f64, end: f64) -> Result<Vec<Value>, String> {
    detect_with(
        path,
        start,
        end,
        &DetectorParams::default(),
        &mut |_| {},
        None,
    )
}

pub fn detect_with(
    path: &Path,
    start: f64,
    end: f64,
    params: &DetectorParams,
    progress: &mut dyn FnMut(ProgressStage),
    cancel: Option<&AtomicBool>,
) -> Result<Vec<Value>, String> {
    params.validate()?;
    if !start.is_finite() || !end.is_finite() || start < 0.0 || end <= start {
        return Err("HUD: нужны конечные границы 0 ≤ start < end".into());
    }
    let fps = params.sample_fps;
    let confirm_sec = params.confirm_sec;
    let sample_step = 1.0 / fps;
    let sample_start = (start - (2.0 * sample_step).max(1.0)).max(0.0);
    let sample_end = end + confirm_sec + (2.0 * sample_step).max(0.80);
    let mut video = Video::open(path, 8).map_err(|e| e.to_string())?;
    let first = video
        .next_picture()
        .map_err(|e| e.to_string())?
        .ok_or("Нет кадров видео")?;
    let origin = first.pts_ns();
    let target = origin
        .checked_add((sample_start * 1e9).round() as i64)
        .ok_or("HUD: неверное начало")?;
    let mut first = Some(first);
    if let Ok(Some((positioned, picture))) = Video::open_at_keyframe(path, 8, target) {
        video = positioned;
        first = Some(picture);
    }
    let mut next = sample_start;
    let mut next_calibration = sample_start;
    let max_pending = (CALIBRATION_BUFFER_SECONDS * fps).ceil() as usize + 2;
    struct PendingFrame {
        time: f64,
        rgb: Vec<u8>,
        width: usize,
        height: usize,
        full_height: usize,
    }

    let mut pending: VecDeque<PendingFrame> = VecDeque::with_capacity(max_pending);
    let mut tracker: Option<Tracker> = None;
    let mut events = Vec::new();
    let mut rgb = Vec::new();
    loop {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Err("Анализ HUD отменён".into());
        }
        let picture = match first.take() {
            Some(picture) => picture,
            None => match video.next_picture().map_err(|e| e.to_string())? {
                Some(picture) => picture,
                None => break,
            },
        };
        let time = (picture.pts_ns() - origin) as f64 / 1e9;
        if time > sample_end {
            break;
        }
        if time + 1e-6 < next {
            continue;
        }
        next = sample_start + (((time + 1e-6 - sample_start) * fps).floor() + 1.0) / fps;
        progress(ProgressStage::ScanningHud {
            current_sec: time.clamp(start, end),
            start_sec: start,
            end_sec: end,
        });
        let (width, full_height) = picture.dimensions();
        let height = full_height.div_ceil(4);
        render_top_rgb24(&picture, height, &mut rgb).map_err(|e| e.to_string())?;
        if let Some(tracker) = &mut tracker {
            let top = Top {
                rgb: &rgb,
                width,
                height,
                full_height,
            };
            tracker.observe(time, &top, &mut events);
            continue;
        }
        if pending.len() >= max_pending {
            pending.pop_front();
        }
        pending.push_back(PendingFrame {
            time,
            rgb: rgb.clone(),
            width,
            height,
            full_height,
        });
        if time >= next_calibration {
            let latest = pending.back().expect("just pushed");
            let latest_top = Top {
                rgb: &latest.rgb,
                width: latest.width,
                height: latest.height,
                full_height: latest.full_height,
            };
            if let Some(layout) = calibrate(&latest_top) {
                let mut roster = Roster::new(layout);
                roster.observe(&latest_top);
                let mut calibrated = Tracker::new(roster, fps, confirm_sec);
                for frame in pending.drain(..) {
                    let top = Top {
                        rgb: &frame.rgb,
                        width: frame.width,
                        height: frame.height,
                        full_height: frame.full_height,
                    };
                    calibrated.observe(frame.time, &top, &mut events);
                }
                tracker = Some(calibrated);
                continue;
            }
            next_calibration = time + 1.0;
        }
    }
    if tracker.is_none() {
        return Err("Не удалось найти две панели игроков HUD в выбранном диапазоне".into());
    }
    events.sort_by(|a, b| a.0.total_cmp(&b.0));
    Ok(events
        .into_iter()
        .filter(|(time, _)| (start..=end).contains(time))
        .map(|(_, event)| event)
        .collect())
}

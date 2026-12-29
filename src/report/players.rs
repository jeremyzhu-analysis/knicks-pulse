//! Player-level season impact, on/off splits, quarter splits, and 2-man pairings.

use std::collections::HashMap;

use schemars::JsonSchema;
use serde::Serialize;
use ts_rs::TS;

use crate::report::dates::last_name;
use crate::report::lineups::{FloorPeriod, Replay};
use crate::report::load::{Game, PlayerGame};
use crate::report::team::{ratio, sum};

/// Thresholds for the impact label. Per-game numbers unless named per 36.
mod impact {
    pub const LOW_MINUTES: i32 = 60;
    pub const DRAG_ON_OFF: f64 = -9.0;
    pub const LIFT_ON_OFF: f64 = 8.0;
    pub const TWO_WAY_PTS: f64 = 10.0;
    pub const TWO_WAY_STOCKS: f64 = 2.0;
    pub const SCORING_PTS: f64 = 12.0;
    pub const SCORING_PER36: f64 = 15.0;
    pub const SCORING_TS: f64 = 0.56;
    pub const CREATION_AST_PER36: f64 = 6.0;
    pub const CREATION_AST_PER_TOV: f64 = 2.0;
    pub const DISRUPTION_STL_PER36: f64 = 1.6;
    pub const RIM_BLK_PER36: f64 = 1.5;
    pub const REBOUNDING_PER36: f64 = 9.0;
}

#[derive(Serialize, TS, JsonSchema, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub enum ImpactKind {
    LowMinutes,
    LineupDrag,
    TwoWay,
    Scoring,
    Creation,
    LineupLift,
    Disruption,
    RimProtection,
    Rebounding,
    Mixed,
}

#[derive(Serialize, TS, JsonSchema, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
#[ts(export)]
pub enum ImpactTone {
    Score,
    Lift,
    Drag,
    Muted,
}

#[derive(Debug, Serialize, TS, JsonSchema, Clone, Copy)]
#[ts(export)]
pub struct Impact {
    pub kind: ImpactKind,
    pub tone: ImpactTone,
}

/// A player's season in one quarter.
#[derive(Debug, Serialize, TS, JsonSchema, Clone)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct PlayerQuarter {
    pub quarter: i32,
    /// Points per game, over the games whose play-by-play adds up to the
    /// player's points; null without such a game.
    pub pts: Option<f64>,
    /// Net points per game while on the floor, and the opponent's points per
    /// 48 minutes then; null without a usable replay.
    pub plus_minus: Option<f64>,
    pub opp48: Option<f64>,
}

#[derive(Debug, Serialize, TS, JsonSchema, Clone)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct PlayerRow {
    pub id: u32,
    pub name: String,
    pub last: String,
    pub position: Option<String>,
    pub gp: i32,
    pub minutes: i32,
    pub mpg: f64,
    pub ppg: f64,
    pub rpg: f64,
    pub apg: f64,
    pub spg: f64,
    pub bpg: f64,
    pub topg: f64,
    pub ts: f64,
    /// Share of the team's possessions the player ended while on the floor,
    /// in percent: each game's rate weighted by the minutes played in it.
    pub usg: f64,
    pub plus_minus: f64,
    /// Net points per 48 with the player on and off the floor; null without a usable replay.
    pub on48: Option<f64>,
    pub off48: Option<f64>,
    /// Points per 48 by the team and by its opponent, with the player on and off.
    pub team48_on: Option<f64>,
    pub team48_off: Option<f64>,
    pub opp48: Option<f64>,
    pub opp48_off: Option<f64>,
    /// Q1 to Q4.
    pub quarters: Vec<PlayerQuarter>,
    /// `on48 - off48`.
    pub on_off: Option<f64>,
    /// The same player's `on_off` in the regular season before; set only in
    /// the current season.
    pub previous_on_off: Option<f64>,
    pub impact: Impact,
}

#[derive(Debug, Serialize, TS, JsonSchema, Clone, Copy)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct PairCell {
    pub seconds: f64,
    pub net48: f64,
}

#[derive(Debug, Serialize, TS, JsonSchema)]
#[ts(export)]
pub struct PairPlayer {
    pub id: u32,
    pub last: String,
}

#[derive(Debug, Serialize, TS, JsonSchema)]
#[ts(export)]
pub struct PairExtreme {
    pub a: String,
    pub b: String,
    pub cell: PairCell,
}

#[derive(Debug, Serialize, TS, JsonSchema)]
#[ts(export)]
pub struct Pairs {
    pub players: Vec<PairPlayer>,
    /// cells[i][j]; the diagonal is the player alone. null under the minute floor.
    pub cells: Vec<Vec<Option<PairCell>>>,
    pub best: Option<PairExtreme>,
    pub worst: Option<PairExtreme>,
}

#[derive(Debug, Serialize, TS, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct PlayerReport {
    pub players: Vec<PlayerRow>,
    pub pairs: Pairs,
    pub replayed_games: i32,
}

/// Pairings below this shared court time are omitted from the heatmap.
pub const PAIR_MIN_SECONDS: f64 = 8.0 * 60.0;
/// Top players by minutes included in the pairings matrix.
const PAIR_PLAYERS: usize = 8;

fn per48(points: f64, seconds: f64) -> f64 {
    if seconds == 0.0 {
        0.0
    } else {
        (points / seconds) * 2880.0
    }
}

fn impact_of(p: &PlayerRow, on_off: Option<f64>) -> Impact {
    let per36 = |value: f64| ratio(value * f64::from(p.gp) * 36.0, f64::from(p.minutes));
    let make = |kind, tone| Impact { kind, tone };
    if p.minutes < impact::LOW_MINUTES {
        return make(ImpactKind::LowMinutes, ImpactTone::Muted);
    }
    if on_off.is_some_and(|d| d <= impact::DRAG_ON_OFF) {
        return make(ImpactKind::LineupDrag, ImpactTone::Drag);
    }
    if p.ppg >= impact::TWO_WAY_PTS && p.spg + p.bpg >= impact::TWO_WAY_STOCKS {
        return make(ImpactKind::TwoWay, ImpactTone::Lift);
    }
    if p.ppg >= impact::SCORING_PTS
        || (per36(p.ppg) >= impact::SCORING_PER36 && p.ts >= impact::SCORING_TS)
    {
        return make(ImpactKind::Scoring, ImpactTone::Score);
    }
    if per36(p.apg) >= impact::CREATION_AST_PER36 && p.apg >= impact::CREATION_AST_PER_TOV * p.topg
    {
        return make(ImpactKind::Creation, ImpactTone::Score);
    }
    if on_off.is_some_and(|d| d >= impact::LIFT_ON_OFF) {
        return make(ImpactKind::LineupLift, ImpactTone::Lift);
    }
    if per36(p.spg) >= impact::DISRUPTION_STL_PER36 {
        return make(ImpactKind::Disruption, ImpactTone::Muted);
    }
    if per36(p.bpg) >= impact::RIM_BLK_PER36 {
        return make(ImpactKind::RimProtection, ImpactTone::Muted);
    }
    if per36(p.rpg) >= impact::REBOUNDING_PER36 {
        return make(ImpactKind::Rebounding, ImpactTone::Muted);
    }
    make(ImpactKind::Mixed, ImpactTone::Muted)
}

#[derive(Default, Clone, Copy)]
struct FloorTime {
    seconds: f64,
    pts_for: i32,
    pts_against: i32,
}

impl FloorTime {
    fn add(&mut self, seconds: f64, pts_for: i32, pts_against: i32) {
        self.seconds += seconds;
        self.pts_for += pts_for;
        self.pts_against += pts_against;
    }
}

/// A possession ends with a shot, a trip to the line or a turnover.
fn possessions_used(fga: i32, fta: i32, tov: i32) -> f64 {
    f64::from(fga) + 0.44 * f64::from(fta) + f64::from(tov)
}

/// The player's share of the team's possessions in one game, in percent,
/// scaled to the time they were on the floor.
fn usage(p: &PlayerGame, game: &Game) -> f64 {
    let team_minutes: i32 = game.players.iter().map(|l| l.minutes).sum();
    let team = possessions_used(game.us.fga, game.us.fta, game.us.tov);
    if p.minutes <= 0 || team <= 0.0 {
        return 0.0;
    }
    100.0 * possessions_used(p.fga, p.fta, p.tov) * (f64::from(team_minutes) / 5.0)
        / (f64::from(p.minutes) * team)
}

/// Each game's points by period, by game id.
pub type PeriodPoints<'a> = HashMap<&'a str, HashMap<u32, Vec<i32>>>;

/// One quarter of a player's season, summed over games.
#[derive(Default, Clone, Copy)]
struct QuarterTotals {
    /// Games whose play-by-play adds up to the player's points.
    scored_games: i32,
    pts: i32,
    /// Replayed games the player appeared in.
    floor_games: i32,
    floor: FloorPeriod,
}

pub fn player_report(
    games: &[&Game],
    replays: &HashMap<&str, Replay>,
    points: &PeriodPoints,
) -> PlayerReport {
    let mut team = FloorTime::default();
    let mut on: HashMap<u32, FloorTime> = HashMap::new();
    let mut together: HashMap<(u32, u32), FloorTime> = HashMap::new();
    let mut replayed_games = 0;
    for game in games {
        let Some(replay) = replays.get(game.id.as_str()).filter(|r| r.ok) else {
            continue;
        };
        replayed_games += 1;
        for l in &replay.lineups {
            team.add(l.seconds, l.pts_for, l.pts_against);
            for &a in &l.players {
                on.entry(a)
                    .or_default()
                    .add(l.seconds, l.pts_for, l.pts_against);
                for &b in &l.players {
                    if a >= b {
                        continue;
                    }
                    together
                        .entry((a, b))
                        .or_default()
                        .add(l.seconds, l.pts_for, l.pts_against);
                }
            }
        }
    }

    // Players in order of first appearance; it breaks ties in the minutes sort below.
    let mut order: Vec<u32> = Vec::new();
    let mut by_id: HashMap<u32, Vec<&PlayerGame>> = HashMap::new();
    let mut usage_minutes: HashMap<u32, f64> = HashMap::new();
    let mut quarters: HashMap<u32, [QuarterTotals; 4]> = HashMap::new();
    for game in games {
        let replay = replays.get(game.id.as_str()).filter(|r| r.ok);
        let game_points = points.get(game.id.as_str());
        for p in &game.players {
            by_id
                .entry(p.player_id)
                .or_insert_with(|| {
                    order.push(p.player_id);
                    Vec::new()
                })
                .push(p);
            *usage_minutes.entry(p.player_id).or_default() += usage(p, game) * f64::from(p.minutes);
            let totals = quarters.entry(p.player_id).or_default();
            let scored = game_points.and_then(|g| g.get(&p.player_id));
            let floor = replay.and_then(|r| r.periods.get(&p.player_id));
            for (q, total) in totals.iter_mut().enumerate() {
                if let Some(scored) = scored {
                    total.scored_games += 1;
                    total.pts += scored.get(q).copied().unwrap_or(0);
                }
                if let Some(floor) = floor {
                    let f = floor.get(q).copied().unwrap_or_default();
                    total.floor_games += 1;
                    total.floor.seconds += f.seconds;
                    total.floor.pts_for += f.pts_for;
                    total.floor.pts_against += f.pts_against;
                }
            }
        }
    }

    let mut players: Vec<PlayerRow> = order
        .iter()
        .map(|id| {
            let lines = &by_id[id];
            let first = lines[0];
            let gp = i32::try_from(lines.len()).unwrap_or(i32::MAX);
            let n = f64::from(gp);
            let total = |f: fn(&PlayerGame) -> f64| sum(lines, |l| f(l));
            let minutes = lines.iter().map(|l| l.minutes).sum();
            let floor = on.get(id);
            let off_seconds = team.seconds - floor.map_or(0.0, |f| f.seconds);
            let split = floor.filter(|f| f.seconds > 0.0 && off_seconds > 0.0);
            let quarters = quarters[id]
                .iter()
                .enumerate()
                .map(|(q, t)| PlayerQuarter {
                    quarter: i32::try_from(q).unwrap_or(0) + 1,
                    pts: (t.scored_games > 0).then(|| f64::from(t.pts) / f64::from(t.scored_games)),
                    plus_minus: (t.floor_games > 0).then(|| {
                        f64::from(t.floor.pts_for - t.floor.pts_against) / f64::from(t.floor_games)
                    }),
                    opp48: (t.floor.seconds > 0.0)
                        .then(|| per48(f64::from(t.floor.pts_against), t.floor.seconds)),
                })
                .collect();
            let mut row = PlayerRow {
                id: *id,
                name: first.full_name.clone(),
                last: last_name(&first.full_name),
                position: first.position.clone(),
                gp,
                minutes,
                mpg: f64::from(minutes) / n,
                ppg: total(|l| f64::from(l.pts)) / n,
                rpg: total(|l| f64::from(l.reb)) / n,
                apg: total(|l| f64::from(l.ast)) / n,
                spg: total(|l| f64::from(l.stl)) / n,
                bpg: total(|l| f64::from(l.blk)) / n,
                topg: total(|l| f64::from(l.tov)) / n,
                ts: ratio(
                    total(|l| f64::from(l.pts)),
                    2.0 * total(|l| f64::from(l.fga) + 0.44 * f64::from(l.fta)),
                ),
                usg: ratio(usage_minutes[id], f64::from(minutes)),
                plus_minus: total(|l| f64::from(l.plus_minus)) / n,
                on48: split.map(|f| per48(f64::from(f.pts_for - f.pts_against), f.seconds)),
                off48: split.map(|f| {
                    per48(
                        f64::from(team.pts_for - f.pts_for - (team.pts_against - f.pts_against)),
                        off_seconds,
                    )
                }),
                team48_on: split.map(|f| per48(f64::from(f.pts_for), f.seconds)),
                team48_off: split.map(|f| per48(f64::from(team.pts_for - f.pts_for), off_seconds)),
                opp48: split.map(|f| per48(f64::from(f.pts_against), f.seconds)),
                opp48_off: split
                    .map(|f| per48(f64::from(team.pts_against - f.pts_against), off_seconds)),
                quarters,
                on_off: None,
                previous_on_off: None,
                impact: Impact {
                    kind: ImpactKind::Mixed,
                    tone: ImpactTone::Muted,
                },
            };
            row.on_off = row.on48.zip(row.off48).map(|(a, b)| a - b);
            row.impact = impact_of(&row, row.on_off);
            row
        })
        .collect();
    players.sort_by_key(|p| std::cmp::Reverse(p.minutes));

    let top = &players[..players.len().min(PAIR_PLAYERS)];
    let cell = |f: Option<&FloorTime>| {
        f.filter(|f| f.seconds >= PAIR_MIN_SECONDS)
            .map(|f| PairCell {
                seconds: f.seconds,
                net48: per48(f64::from(f.pts_for - f.pts_against), f.seconds),
            })
    };
    let cells: Vec<Vec<Option<PairCell>>> = top
        .iter()
        .map(|a| {
            top.iter()
                .map(|b| {
                    if a.id == b.id {
                        cell(on.get(&a.id))
                    } else {
                        cell(together.get(&(a.id.min(b.id), a.id.max(b.id))))
                    }
                })
                .collect()
        })
        .collect();
    let mut best: Option<PairExtreme> = None;
    let mut worst: Option<PairExtreme> = None;
    for (i, a) in top.iter().enumerate() {
        for (j, b) in top.iter().enumerate() {
            let Some(c) = cells[i][j].filter(|_| j > i) else {
                continue;
            };
            let extreme = || PairExtreme {
                a: a.last.clone(),
                b: b.last.clone(),
                cell: c,
            };
            if best.as_ref().is_none_or(|x| c.net48 > x.cell.net48) {
                best = Some(extreme());
            }
            if worst.as_ref().is_none_or(|x| c.net48 < x.cell.net48) {
                worst = Some(extreme());
            }
        }
    }

    PlayerReport {
        pairs: Pairs {
            players: top
                .iter()
                .map(|p| PairPlayer {
                    id: p.id,
                    last: p.last.clone(),
                })
                .collect(),
            cells,
            best,
            worst,
        },
        players,
        replayed_games,
    }
}

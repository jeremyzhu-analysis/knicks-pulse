//! Single-game metrics: score flow, four-factor team sides, player game score,
//! points by period, and box-score rows with stints.

use std::collections::{HashMap, HashSet};

use schemars::JsonSchema;
use serde::Serialize;
use ts_rs::TS;

use crate::report::lineups::{GameMoment, Replay, Stint};
use crate::report::load::{BoxScore, Game, PlayerGame};
use crate::report::team::{Side, factor_rows};

/// The score after every scoring play, from the opening tip at 0-0. Points
/// are added up from the plays and given to the scorer's team: ESPN's running
/// score on a play is sometimes a point off the final.
pub fn flow(game: &Game) -> Vec<GameMoment> {
    let ours: HashSet<u32> = game.players.iter().map(|p| p.player_id).collect();
    let mut moments = vec![GameMoment {
        period: 1,
        clock_seconds: 720.0,
        us: 0,
        them: 0,
    }];
    let (mut us, mut them) = (0, 0);
    for play in &game.plays {
        let Some(scorer) = play.players[0].filter(|_| play.score_value > 0) else {
            continue;
        };
        if ours.contains(&scorer) {
            us += play.score_value;
        } else {
            them += play.score_value;
        }
        moments.push(GameMoment {
            period: play.period,
            clock_seconds: play.clock_seconds,
            us,
            them,
        });
    }
    moments
}

/// One team's game: the four factors and where its points came from.
#[derive(Debug, Serialize, TS, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct GameSide {
    pub efg: f64,
    pub tov: f64,
    pub orb: f64,
    pub ftr: f64,
    pub paint: i32,
    pub fast_break: i32,
    pub off_tov: i32,
    /// From the play-by-play; 0 for a team that never led.
    pub largest_lead: i32,
}

/// (the report team, its opponent)
pub fn game_sides(game: &Game, flow: &[GameMoment]) -> (GameSide, GameSide) {
    let build = |side: Side, own: &BoxScore, lead: fn(&GameMoment) -> i32| {
        let rates = factor_rows(&[game], side);
        GameSide {
            efg: rates.efg,
            tov: rates.tov,
            orb: rates.orb,
            ftr: rates.ftr,
            paint: own.paint_pts,
            fast_break: own.fast_break_pts,
            off_tov: own.pts_off_tov,
            largest_lead: flow.iter().map(lead).max().unwrap_or(0).max(0),
        }
    };
    (
        build(Side::Us, &game.us, |m| m.us - m.them),
        build(Side::Them, &game.them, |m| m.them - m.us),
    )
}

/// John Hollinger's game score: a box-score line as one number, on the scale
/// of points.
pub fn game_score(p: &PlayerGame) -> f64 {
    f64::from(p.pts) + 0.4 * f64::from(p.fgm)
        - 0.7 * f64::from(p.fga)
        - 0.4 * f64::from(p.fta - p.ftm)
        + 0.7 * f64::from(p.oreb)
        + 0.3 * f64::from(p.dreb)
        + f64::from(p.stl)
        + 0.7 * f64::from(p.ast)
        + 0.7 * f64::from(p.blk)
        - 0.4 * f64::from(p.pf)
        - f64::from(p.tov)
}

/// Each player's points by period (index 0 is Q1), from the play-by-play.
/// A player is left out when their plays don't add up to their box-score
/// points, so a wrong split is never shown.
pub fn points_by_period(game: &Game) -> HashMap<u32, Vec<i32>> {
    let periods = usize::try_from(game.periods).unwrap_or(0);
    let mut by_player: HashMap<u32, Vec<i32>> = HashMap::new();
    for play in &game.plays {
        let Some(scorer) = play.players[0].filter(|_| play.score_value > 0) else {
            continue;
        };
        let Some(slot) = play
            .period
            .checked_sub(1)
            .and_then(|p| usize::try_from(p).ok())
            .filter(|&i| i < periods)
        else {
            continue;
        };
        let totals = by_player.entry(scorer).or_insert_with(|| vec![0; periods]);
        if let Some(cell) = totals.get_mut(slot) {
            *cell += play.score_value;
        }
    }
    let mut checked = HashMap::new();
    for p in game.players.iter().chain(&game.opponent_players) {
        let points = by_player
            .remove(&p.player_id)
            .unwrap_or_else(|| vec![0; periods]);
        if points.iter().sum::<i32>() == p.pts {
            checked.insert(p.player_id, points);
        }
    }
    checked
}

#[derive(Debug, Serialize, TS, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct GamePlayer {
    pub id: u32,
    pub name: String,
    pub position: Option<String>,
    pub starter: bool,
    pub minutes: i32,
    pub pts: i32,
    pub reb: i32,
    pub ast: i32,
    pub stl: i32,
    pub blk: i32,
    pub tov: i32,
    /// Null without a shot or free throw.
    pub ts: Option<f64>,
    pub plus_minus: i32,
    pub game_score: f64,
    /// Points by period, index 0 is Q1; null when the play-by-play doesn't
    /// add up to the player's points.
    pub points_by_period: Option<Vec<i32>>,
    /// Empty for an opponent, and when the game's replay didn't hold up.
    pub stints: Vec<Stint>,
}

/// Starters first, then by minutes. `replay` is the report team's; pass None
/// for the opponent's players.
pub fn game_players(
    players: &[PlayerGame],
    points_by_period: &HashMap<u32, Vec<i32>>,
    replay: Option<&Replay>,
) -> Vec<GamePlayer> {
    let mut players: Vec<GamePlayer> = players
        .iter()
        .map(|p| {
            let shots = f64::from(p.fga) + 0.44 * f64::from(p.fta);
            GamePlayer {
                id: p.player_id,
                name: p.full_name.clone(),
                position: p.position.clone(),
                starter: p.starter,
                minutes: p.minutes,
                pts: p.pts,
                reb: p.reb,
                ast: p.ast,
                stl: p.stl,
                blk: p.blk,
                tov: p.tov,
                ts: (shots > 0.0).then(|| f64::from(p.pts) / (2.0 * shots)),
                plus_minus: p.plus_minus,
                game_score: game_score(p),
                points_by_period: points_by_period.get(&p.player_id).cloned(),
                stints: replay
                    .filter(|replay| replay.ok)
                    .and_then(|replay| replay.stints.get(&p.player_id))
                    .cloned()
                    .unwrap_or_default(),
            }
        })
        .collect();
    players.sort_by_key(|p| (std::cmp::Reverse(p.starter), std::cmp::Reverse(p.minutes)));
    players
}

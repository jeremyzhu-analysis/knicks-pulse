//! Team-level metrics: ratings, rolling averages, seasons, four factors,
//! quarters, headline selection, and situational splits.

use std::collections::HashMap;

use anyhow::Result;
use jiff::tz::TimeZone;
use schemars::JsonSchema;
use serde::Serialize;
use ts_rs::TS;

use crate::report::dates::{day_number, season_label};
use crate::report::load::{BoxScore, Game};

/// `iter().sum()` starts at -0.0, which would print as -0.0 for an empty sum.
pub(super) fn sum<T>(items: &[T], value: impl Fn(&T) -> f64) -> f64 {
    items.iter().fold(0.0, |total, item| total + value(item))
}

pub(super) fn ratio(a: f64, b: f64) -> f64 {
    if b == 0.0 { 0.0 } else { a / b }
}

pub(super) fn count<T>(items: &[T], test: impl Fn(&T) -> bool) -> i32 {
    i32::try_from(items.iter().filter(|item| test(item)).count()).unwrap_or(i32::MAX)
}

/// Possessions per team, averaging both teams' estimates.
pub fn possessions(game: &Game) -> f64 {
    let estimate = |b: &BoxScore| {
        f64::from(b.fga) + 0.44 * f64::from(b.fta) - f64::from(b.oreb) + f64::from(b.tov)
    };
    (estimate(&game.us) + estimate(&game.them)) / 2.0
}

fn game_minutes(game: &Game) -> f64 {
    f64::from(48 + 5 * (game.periods - 4).max(0))
}

pub fn margin(game: &Game) -> i32 {
    game.pts - game.opp_pts
}

pub fn won(game: &Game) -> bool {
    game.pts > game.opp_pts
}

#[derive(Debug, Serialize, TS, JsonSchema, Clone)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct Ratings {
    pub games: i32,
    pub wins: i32,
    pub losses: i32,
    pub margin: f64,
    pub offense: f64,
    pub defense: f64,
    pub net: f64,
    pub pace: f64,
    pub scored: f64,
    pub allowed: f64,
}

pub fn ratings(games: &[&Game]) -> Ratings {
    let game_count = i32::try_from(games.len()).unwrap_or(i32::MAX);
    let n = f64::from(game_count);
    let poss = sum(games, |g| possessions(g));
    let offense = ratio(100.0 * sum(games, |g| f64::from(g.pts)), poss);
    let defense = ratio(100.0 * sum(games, |g| f64::from(g.opp_pts)), poss);
    let wins = count(games, |g| won(g));
    Ratings {
        games: game_count,
        wins,
        losses: game_count - wins,
        margin: ratio(sum(games, |g| f64::from(margin(g))), n),
        offense,
        defense,
        net: offense - defense,
        pace: ratio(48.0 * poss, sum(games, |g| game_minutes(g))),
        scored: ratio(sum(games, |g| f64::from(g.pts)), n),
        allowed: ratio(sum(games, |g| f64::from(g.opp_pts)), n),
    }
}

/// The margin chart's running averages, in games.
const ROLLING_WINDOWS: [usize; 2] = [5, 10];
/// The running average starts at this game of a season.
const ROLLING_FIRST_GAME: usize = 3;

#[derive(Debug, Serialize, TS, JsonSchema)]
#[ts(export)]
pub struct Rolling {
    pub window: i32,
    /// One per game, oldest first: the average margin of the last `window`
    /// games up to that one, fewer early in the season; null before the
    /// average starts.
    pub values: Vec<Option<f64>>,
}

pub fn rolling_margins(games: &[&Game]) -> Vec<Rolling> {
    ROLLING_WINDOWS
        .iter()
        .map(|&window| Rolling {
            window: i32::try_from(window).unwrap_or(i32::MAX),
            values: (1..=games.len())
                .map(|played| {
                    let last = &games[played.saturating_sub(window)..played];
                    (played >= ROLLING_FIRST_GAME)
                        .then(|| sum(last, |g| f64::from(margin(g))) / last.len() as f64)
                })
                .collect(),
        })
        .collect()
}

// ---------------------------------------------------------------- seasons

#[derive(Debug)]
pub struct Season<'a> {
    pub key: String,
    pub year: i32,
    pub season_type: i32,
    pub label: String,
    pub games: Vec<&'a Game>,
    pub ratings: Ratings,
}

pub(super) fn group_seasons(games: &[Game]) -> Vec<Season<'_>> {
    let mut order: Vec<String> = Vec::new();
    let mut map: HashMap<String, Vec<&Game>> = HashMap::new();
    for game in games {
        let key = format!("{}:{}", game.season_year, game.season_type);
        if !map.contains_key(&key) {
            order.push(key.clone());
        }
        map.entry(key).or_default().push(game);
    }
    let mut seasons: Vec<Season> = order
        .into_iter()
        .map(|key| {
            let list = map.remove(&key).unwrap_or_default();
            let first = list[0];
            Season {
                year: first.season_year,
                season_type: first.season_type,
                label: season_label(first.season_year, first.season_type),
                ratings: ratings(&list),
                games: list,
                key,
            }
        })
        .collect();
    seasons.sort_by(|a, b| b.year.cmp(&a.year).then(a.season_type.cmp(&b.season_type)));
    seasons
}

// ---------------------------------------------------------------- four factors

#[derive(Debug, Serialize, TS, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct Factor {
    pub label: String,
    pub now: f64,
    pub was: f64,
    pub is_percent: bool,
    /// True when a higher value is good for the report team.
    pub higher_helps: bool,
}

#[derive(Debug, Serialize, TS, JsonSchema)]
#[ts(export)]
pub struct Factors {
    pub offense: Vec<Factor>,
    pub defense: Vec<Factor>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Side {
    Us,
    Them,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct FactorRows {
    pub efg: f64,
    pub tov: f64,
    pub orb: f64,
    pub ftr: f64,
    pub paint: f64,
    pub fast_break: f64,
    pub off_tov: f64,
}

pub(super) fn factor_rows(games: &[&Game], side: Side) -> FactorRows {
    let own = |g: &Game| if side == Side::Us { g.us } else { g.them };
    let other = |g: &Game| if side == Side::Us { g.them } else { g.us };
    let n = games.len() as f64;
    let total = |f: &dyn Fn(BoxScore, BoxScore) -> f64| sum(games, |g| f(own(g), other(g)));
    FactorRows {
        efg: ratio(
            total(&|o, _| f64::from(o.fgm) + 0.5 * f64::from(o.fg3m)),
            total(&|o, _| f64::from(o.fga)),
        ),
        tov: ratio(
            total(&|o, _| f64::from(o.tov)),
            total(&|o, _| f64::from(o.fga) + 0.44 * f64::from(o.fta) + f64::from(o.tov)),
        ),
        orb: ratio(
            total(&|o, _| f64::from(o.oreb)),
            total(&|o, x| f64::from(o.oreb + x.dreb)),
        ),
        ftr: ratio(
            total(&|o, _| f64::from(o.fta)),
            total(&|o, _| f64::from(o.fga)),
        ),
        paint: ratio(total(&|o, _| f64::from(o.paint_pts)), n),
        fast_break: ratio(total(&|o, _| f64::from(o.fast_break_pts)), n),
        off_tov: ratio(total(&|o, _| f64::from(o.pts_off_tov)), n),
    }
}

pub fn factors(now: &[&Game], was: &[&Game]) -> Factors {
    let build = |side: Side, prefix: &str, offense: bool| {
        let a = factor_rows(now, side);
        let b = factor_rows(was, side);
        let row = |label: &str,
                   pick: fn(&FactorRows) -> f64,
                   is_percent: bool,
                   higher_is_good_for_shooter: bool| {
            let label = if prefix.is_empty() {
                label.to_string()
            } else {
                let mut chars = label.chars();
                let first = chars
                    .next()
                    .map(|c| c.to_lowercase().to_string())
                    .unwrap_or_default();
                format!("{prefix} {first}{}", chars.as_str())
            };
            Factor {
                label,
                now: pick(&a),
                was: pick(&b),
                is_percent,
                higher_helps: if offense {
                    higher_is_good_for_shooter
                } else {
                    !higher_is_good_for_shooter
                },
            }
        };
        vec![
            row("Effective field-goal %", |r| r.efg, true, true),
            row("Turnover rate", |r| r.tov, true, false),
            row("Offensive rebound rate", |r| r.orb, true, true),
            row("Free-throw rate", |r| r.ftr, true, true),
            row("Points in the paint", |r| r.paint, false, true),
            row("Fast-break points", |r| r.fast_break, false, true),
            row("Points off turnovers", |r| r.off_tov, false, true),
        ]
    };
    Factors {
        offense: build(Side::Us, "", true),
        defense: build(Side::Them, "Opponent", false),
    }
}

// ---------------------------------------------------------------- quarters

#[derive(Debug, Serialize, TS, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct QuarterRow {
    pub quarter: i32,
    pub scored: f64,
    pub allowed: f64,
    pub margin: f64,
    pub ahead: i32,
    pub behind: i32,
    pub tied: i32,
    pub last_margin: Option<f64>,
}

fn period_pts(list: &[i32], q: usize) -> i32 {
    list.get(q).copied().unwrap_or(0)
}

fn quarter_diff(g: &Game, q: usize) -> i32 {
    period_pts(&g.us_by_period, q) - period_pts(&g.them_by_period, q)
}

fn quarter_margin(games: &[&Game], q: usize) -> f64 {
    ratio(
        sum(games, |g| f64::from(quarter_diff(g, q))),
        games.len() as f64,
    )
}

pub fn quarters(now: &[&Game], was: Option<&[&Game]>) -> Vec<QuarterRow> {
    (0..4)
        .map(|q| {
            let diffs: Vec<i32> = now.iter().map(|g| quarter_diff(g, q)).collect();
            QuarterRow {
                quarter: i32::try_from(q).unwrap_or(0) + 1,
                scored: ratio(
                    sum(now, |g| f64::from(period_pts(&g.us_by_period, q))),
                    now.len() as f64,
                ),
                allowed: ratio(
                    sum(now, |g| f64::from(period_pts(&g.them_by_period, q))),
                    now.len() as f64,
                ),
                margin: quarter_margin(now, q),
                ahead: count(&diffs, |&d| d > 0),
                behind: count(&diffs, |&d| d < 0),
                tied: count(&diffs, |&d| d == 0),
                last_margin: was.filter(|w| !w.is_empty()).map(|w| quarter_margin(w, q)),
            }
        })
        .collect()
}

// ---------------------------------------------------------------- headline

/// What the hero leads with: the number that moved most since last season.
#[derive(Serialize, TS, JsonSchema, PartialEq, Debug)]
#[serde(rename_all = "camelCase", tag = "kind")]
#[ts(export)]
pub enum Headline {
    /// No last season to compare with.
    Games {
        games: i32,
    },
    /// Points per 100 possessions scored, against last season.
    Offense {
        change: f64,
    },
    /// Points per 100 possessions allowed, against last season.
    Defense {
        change: f64,
    },
    Quarter {
        quarter: i32,
        margin: f64,
        was: f64,
    },
    /// Nothing moved by a full point.
    Net {
        net: f64,
        was: f64,
    },
}

/// A change smaller than this doesn't make the headline.
const HEADLINE_MIN_CHANGE: f64 = 1.0;
/// A quarter's margin can make the headline from this many games.
const HEADLINE_QUARTER_GAMES: i32 = 2;

/// The largest change among offense, defense and each quarter's margin; the
/// earlier of two equal ones, in that order.
pub fn headline(now: &Ratings, was: Option<&Ratings>, quarters: &[QuarterRow]) -> Headline {
    let Some(was) = was.filter(|w| w.games > 0) else {
        return Headline::Games { games: now.games };
    };
    let offense = now.offense - was.offense;
    let defense = now.defense - was.defense;
    let mut stories = vec![
        (offense.abs(), Headline::Offense { change: offense }),
        (defense.abs(), Headline::Defense { change: defense }),
    ];
    if now.games >= HEADLINE_QUARTER_GAMES {
        for q in quarters {
            if let Some(last) = q.last_margin {
                stories.push((
                    (q.margin - last).abs(),
                    Headline::Quarter {
                        quarter: q.quarter,
                        margin: q.margin,
                        was: last,
                    },
                ));
            }
        }
    }
    let mut best = stories.remove(0);
    for story in stories {
        if story.0 > best.0 {
            best = story;
        }
    }
    if best.0 >= HEADLINE_MIN_CHANGE {
        best.1
    } else {
        Headline::Net {
            net: now.net,
            was: was.net,
        }
    }
}

// ---------------------------------------------------------------- situations

#[derive(Debug, Serialize, TS, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct Split {
    pub games: i32,
    pub wins: i32,
    pub losses: i32,
    pub margin: f64,
    pub net: f64,
}

#[derive(Debug, Serialize, TS, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct Situation {
    pub label: String,
    pub now: Option<Split>,
    pub last: Option<Split>,
}

fn split(games: &[&Game]) -> Option<Split> {
    if games.is_empty() {
        return None;
    }
    let r = ratings(games);
    Some(Split {
        games: r.games,
        wins: r.wins,
        losses: r.losses,
        margin: r.margin,
        net: r.net,
    })
}

fn situation_games<'a>(
    games: &[&'a Game],
    new_york: &TimeZone,
) -> Result<Vec<(&'static str, Vec<&'a Game>)>> {
    // Days of rest and the previous result, for every game but the first.
    let mut rest_of: Vec<Option<i64>> = vec![None; games.len()];
    let mut after: Vec<Option<bool>> = vec![None; games.len()];
    for i in 1..games.len() {
        let previous = games[i - 1];
        rest_of[i] = Some(
            day_number(games[i].starts_at, new_york)?
                - day_number(previous.starts_at, new_york)?
                - 1,
        );
        after[i] = Some(won(previous));
    }
    let pick = |test: &dyn Fn(usize) -> bool| -> Vec<&'a Game> {
        games
            .iter()
            .enumerate()
            .filter(|(i, _)| test(*i))
            .map(|(_, g)| *g)
            .collect()
    };
    let rest = |test: fn(i64) -> bool| pick(&|i| rest_of[i].is_some_and(test));
    Ok(vec![
        ("Home", pick(&|i| games[i].home && !games[i].neutral)),
        ("Road", pick(&|i| !games[i].home && !games[i].neutral)),
        ("Back-to-back", rest(|d| d == 0)),
        ("One day off", rest(|d| d == 1)),
        ("Two or more days off", rest(|d| d >= 2)),
        ("After a win", pick(&|i| after[i] == Some(true))),
        ("After a loss", pick(&|i| after[i] == Some(false))),
    ])
}

pub fn situations(
    now: &[&Game],
    was: Option<&[&Game]>,
    new_york: &TimeZone,
) -> Result<Vec<Situation>> {
    let last = was.map(|w| situation_games(w, new_york)).transpose()?;
    Ok(situation_games(now, new_york)?
        .into_iter()
        .enumerate()
        .map(|(i, (label, games))| Situation {
            label: label.to_string(),
            now: split(&games),
            last: last.as_ref().and_then(|l| split(&l[i].1)),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rated(games: i32, offense: f64, defense: f64) -> Ratings {
        Ratings {
            games,
            wins: 0,
            losses: 0,
            margin: 0.0,
            offense,
            defense,
            net: offense - defense,
            pace: 0.0,
            scored: 0.0,
            allowed: 0.0,
        }
    }

    fn quarter(quarter: i32, margin: f64, last_margin: Option<f64>) -> QuarterRow {
        QuarterRow {
            quarter,
            scored: 0.0,
            allowed: 0.0,
            margin,
            ahead: 0,
            behind: 0,
            tied: 0,
            last_margin,
        }
    }

    #[test]
    fn headline_takes_the_largest_change() {
        let was = rated(82, 115.0, 112.0);
        assert_eq!(
            headline(&rated(10, 118.0, 113.0), None, &[]),
            Headline::Games { games: 10 }
        );
        assert_eq!(
            headline(&rated(10, 118.0, 113.0), Some(&was), &[]),
            Headline::Offense { change: 3.0 }
        );
        assert_eq!(
            headline(&rated(10, 116.0, 108.0), Some(&was), &[]),
            Headline::Defense { change: -4.0 }
        );
        let quarters = [quarter(1, 0.5, Some(0.0)), quarter(3, -4.0, Some(2.5))];
        assert_eq!(
            headline(&rated(10, 118.0, 113.0), Some(&was), &quarters),
            Headline::Quarter {
                quarter: 3,
                margin: -4.0,
                was: 2.5
            }
        );
        // One game is too few for a quarter to lead.
        assert_eq!(
            headline(&rated(1, 118.0, 113.0), Some(&was), &quarters),
            Headline::Offense { change: 3.0 }
        );
        // Equal changes: offense comes before defense.
        assert_eq!(
            headline(&rated(10, 117.0, 114.0), Some(&was), &[]),
            Headline::Offense { change: 2.0 }
        );
        assert_eq!(
            headline(&rated(10, 115.5, 112.5), Some(&was), &[]),
            Headline::Net { net: 3.0, was: 3.0 }
        );
    }
}

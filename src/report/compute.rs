//! Top-level report assembly across seasons, playoffs, and games.
//! Sums run left to right from 0.0 in a fixed order (games by date, lineups in
//! order of first appearance); a different order changes the last digits.

use std::collections::HashMap;

use schemars::JsonSchema;
use serde::Serialize;
use ts_rs::TS;

use crate::report::lineups::{Replay, replay_game};
use crate::report::load::{Dataset, Game};
use crate::report::team::{count, group_seasons};

pub use crate::report::game::{
    GamePlayer, GameSide, flow, game_players, game_sides, points_by_period,
};
pub use crate::report::players::{
    PAIR_MIN_SECONDS, PeriodPoints, PlayerReport, PlayerRow, player_report,
};
pub use crate::report::shots::{ShotMap, shot_map};
pub use crate::report::team::{
    Factors, Headline, QuarterRow, Ratings, Rolling, Season, Situation, factors, headline,
    quarters, ratings, rolling_margins, situations, won,
};

#[derive(Debug)]
pub struct SeasonReport<'a> {
    pub season: Season<'a>,
    pub player_report: PlayerReport,
}

#[derive(Debug, Serialize, TS, JsonSchema)]
#[ts(export)]
pub struct LastSeries {
    pub round: String,
    pub wins: i32,
    pub losses: i32,
    pub opponent: String,
}

/// A stored season that ended with the title.
#[derive(Debug, Serialize, TS, JsonSchema)]
#[ts(export)]
pub struct Champion {
    /// The Finals.
    pub wins: i32,
    pub losses: i32,
    pub opponent: String,
}

/// The title takes four wins in the Finals.
const FINALS_WINS: i32 = 4;

/// The most recent playoffs whose "NBA Finals" games the team won.
fn champion(seasons: &[SeasonReport]) -> Option<Champion> {
    seasons
        .iter()
        .filter(|s| s.season.season_type == 3)
        .find_map(|playoffs| {
            let finals: Vec<&Game> = playoffs
                .season
                .games
                .iter()
                .copied()
                .filter(|g| {
                    g.note
                        .as_deref()
                        .and_then(|n| n.get(.."NBA Finals".len()))
                        .is_some_and(|start| start.eq_ignore_ascii_case("NBA Finals"))
                })
                .collect();
            let wins = count(&finals, |g| won(g));
            let losses = i32::try_from(finals.len()).unwrap_or(i32::MAX) - wins;
            (wins >= FINALS_WINS && wins > losses).then(|| Champion {
                wins,
                losses,
                opponent: finals
                    .last()
                    .map_or_else(String::new, |g| g.opponent.name.clone()),
            })
        })
}

#[derive(Debug)]
pub struct Report<'a> {
    pub game_count: i32,
    pub replayed_games: i32,
    /// Most recent first: current regular season, then older ones.
    pub seasons: Vec<SeasonReport<'a>>,
    /// Indexes into `seasons`.
    pub current: Option<usize>,
    pub last_regular: Option<usize>,
    pub latest_game: Option<&'a Game>,
    pub last_series: Option<LastSeries>,
    pub champion: Option<Champion>,
    pub points: PeriodPoints<'a>,
}

/// "NBA Finals - Game 5" -> "Finals"
fn round_name(note: Option<&str>) -> Option<String> {
    let note = note.filter(|n| !n.is_empty())?;
    let without_game = strip_game_suffix(note).unwrap_or(note);
    let without_nba = without_game
        .strip_prefix("NBA")
        .filter(|rest| rest.starts_with(char::is_whitespace))
        .map_or(without_game, str::trim_start);
    let round = without_nba.trim();
    (!round.is_empty()).then(|| round.to_string())
}

/// Removes a trailing `\s*-\s*Game \d+` (case-insensitive), if there is one.
fn strip_game_suffix(note: &str) -> Option<&str> {
    let digits = note.len() - note.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    if digits == 0 {
        return None;
    }
    let before_digits = &note[..note.len() - digits];
    let game = before_digits.len().checked_sub("game ".len())?;
    if !before_digits.is_char_boundary(game) || !before_digits[game..].eq_ignore_ascii_case("game ")
    {
        return None;
    }
    let before_dash = before_digits[..game].trim_end().strip_suffix('-')?;
    Some(before_dash.trim_end())
}

pub fn build_report(data: &Dataset) -> Report<'_> {
    let replays: HashMap<&str, Replay> = data
        .games
        .iter()
        .map(|g| (g.id.as_str(), replay_game(g)))
        .collect();
    let points: PeriodPoints = data
        .games
        .iter()
        .map(|g| (g.id.as_str(), points_by_period(g)))
        .collect();
    let mut seasons: Vec<SeasonReport> = group_seasons(&data.games)
        .into_iter()
        .map(|season| SeasonReport {
            player_report: player_report(&season.games, &replays, &points),
            season,
        })
        .collect();
    let regular: Vec<usize> = (0..seasons.len())
        .filter(|&i| seasons[i].season.season_type == 2)
        .collect();
    let current = regular
        .first()
        .copied()
        .or(if seasons.is_empty() { None } else { Some(0) });
    let last_regular = current.and_then(|c| {
        let year = seasons[c].season.year;
        regular
            .iter()
            .copied()
            .find(|&i| seasons[i].season.year == year - 1)
    });

    if let (Some(current), Some(last)) = (current, last_regular) {
        let before: HashMap<u32, Option<f64>> = seasons[last]
            .player_report
            .players
            .iter()
            .map(|p| (p.id, p.on_off))
            .collect();
        for p in &mut seasons[current].player_report.players {
            p.previous_on_off = before.get(&p.id).copied().flatten();
        }
    }

    let last_series = seasons
        .iter()
        .find(|s| s.season.season_type == 3)
        .and_then(|playoffs| {
            let final_game = *playoffs.season.games.last()?;
            let series: Vec<&Game> = playoffs
                .season
                .games
                .iter()
                .copied()
                .filter(|g| g.opponent.id == final_game.opponent.id)
                .collect();
            let wins = count(&series, |g| won(g));
            Some(LastSeries {
                round: round_name(final_game.note.as_deref()).unwrap_or_else(|| "Playoffs".into()),
                wins,
                losses: i32::try_from(series.len()).unwrap_or(i32::MAX) - wins,
                opponent: final_game.opponent.name.clone(),
            })
        });

    Report {
        champion: champion(&seasons),
        game_count: i32::try_from(data.games.len()).unwrap_or(i32::MAX),
        replayed_games: i32::try_from(replays.values().filter(|r| r.ok).count())
            .unwrap_or(i32::MAX),
        seasons,
        current,
        last_regular,
        latest_game: data.games.last(),
        last_series,
        points,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_names() {
        assert_eq!(
            round_name(Some("NBA Finals - Game 5")).as_deref(),
            Some("Finals")
        );
        assert_eq!(
            round_name(Some("East 1st Round - Game 7")).as_deref(),
            Some("East 1st Round")
        );
        assert_eq!(
            round_name(Some("East Semifinals -game 12")).as_deref(),
            Some("East Semifinals")
        );
        assert_eq!(
            round_name(Some("NBA Cup Final")).as_deref(),
            Some("Cup Final")
        );
        assert_eq!(round_name(Some("NBAX - Game 1")).as_deref(), Some("NBAX"));
        assert_eq!(round_name(Some("Game 3")).as_deref(), Some("Game 3"));
        assert_eq!(round_name(Some(" - Game 3")), None);
        assert_eq!(round_name(Some("")), None);
        assert_eq!(round_name(None), None);
    }
}

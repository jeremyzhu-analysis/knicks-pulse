//! The JSON the page reads from the `/api` routes. ts-rs writes matching
//! TypeScript types to web/src/api when `cargo test` runs.

use anyhow::Result;
use schemars::JsonSchema;
use serde::Serialize;
use ts_rs::TS;

use crate::report::compute::PAIR_MIN_SECONDS;
use crate::report::compute::{
    Champion, Factors, GamePlayer, GameSide, Headline, LastSeries, PeriodPoints, PlayerReport,
    PlayerRow, QuarterRow, Ratings, Report as Computed, Rolling, SeasonReport, ShotMap, Situation,
    build_report, factors, flow, game_players, game_sides, headline, points_by_period, quarters,
    ratings, rolling_margins, shot_map, situations, won,
};
use crate::report::dates::new_york;
use crate::report::lineups::{GameMoment, REPLAY_TOLERANCE, replay_game};
use crate::report::load::{self, Dataset};

#[derive(Debug, Serialize, TS, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct Report {
    /// ISO 8601 in UTC.
    pub synced_at: Option<String>,
    pub game_count: i32,
    pub replayed_games: i32,
    /// A replay counts when every player's replayed plus-minus is within this many points of the box score.
    pub replay_tolerance: i32,
    /// Pairings with less shared time than this are left blank.
    pub pair_min_seconds: f64,
    /// Most recent first: current regular season, then older ones.
    pub seasons: Vec<Season>,
    /// Keys into `seasons`.
    pub current_key: Option<String>,
    pub last_regular_key: Option<String>,
    pub latest_game: Option<LatestGame>,
    /// Null without a current season.
    pub headline: Option<Headline>,
    pub last_series: Option<LastSeries>,
    pub champion: Option<Champion>,
    /// Current season against last regular season; null without a current season.
    pub quarters: Option<Vec<QuarterRow>>,
    /// Null unless both seasons exist.
    pub factors: Option<Factors>,
    pub situations: Option<Vec<Situation>>,
}

/// `GET /api/sync`.
#[derive(Debug, Serialize, TS, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct SyncStatus {
    /// When a sync last ran to the end, ISO 8601 in UTC; null before the first.
    pub checked_at: Option<String>,
}

/// `POST /api/sync`.
#[derive(Debug, Serialize, TS, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct SyncOutcome {
    /// True when another sync was running, so this request started none.
    pub busy: bool,
    /// Games stored for the first time.
    pub added: i32,
    /// Games that were stored before and written again.
    pub updated: i32,
    pub checked_at: Option<String>,
}

#[derive(Debug, Serialize, TS, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct Season {
    /// "2027:2": ESPN season year and type.
    pub key: String,
    pub year: i32,
    /// 2 regular season, 3 playoffs.
    pub r#type: i32,
    pub label: String,
    pub ratings: Ratings,
    /// Oldest first.
    pub games: Vec<Game>,
    /// The margin's running average over `games`, one entry per window length.
    pub rolling: Vec<Rolling>,
    pub player_report: PlayerReport,
}

#[derive(Debug, Serialize, TS, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct Opponent {
    pub id: u32,
    pub abbreviation: String,
    pub name: String,
}

/// One game seen from the report team's side.
#[derive(Debug, Serialize, TS, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct Game {
    pub id: String,
    /// ISO 8601 in UTC.
    pub starts_at: String,
    /// True for the designated home team, also at a neutral site.
    pub home: bool,
    pub neutral: bool,
    pub opponent: Opponent,
    pub venue: Option<String>,
    pub attendance: Option<u32>,
    pub note: Option<String>,
    pub periods: i32,
    pub pts: i32,
    pub opp_pts: i32,
    /// Points by period, index 0 is Q1.
    pub us_by_period: Vec<i32>,
    pub them_by_period: Vec<i32>,
    /// Points per 100 possessions in this game.
    pub offense: f64,
    pub defense: f64,
}

#[derive(Debug, Serialize, TS, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct TopScorer {
    pub full_name: String,
    pub pts: i32,
}

#[derive(Debug, Serialize, TS, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct LatestGame {
    #[serde(flatten)]
    pub game: Game,
    /// First player with the most points, in box-score order.
    pub top_scorer: Option<TopScorer>,
}

#[derive(Debug, Serialize, TS, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct GameDetail {
    #[serde(flatten)]
    pub game: Game,
    /// False when the lineup replay is too far from the box score to show stints.
    pub replayed: bool,
    pub replay_tolerance: i32,
    /// The score after every play that changed it, starting at 0-0.
    pub flow: Vec<GameMoment>,
    pub us: GameSide,
    pub them: GameSide,
    pub players: Vec<GamePlayer>,
    pub opponents: Vec<GamePlayer>,
}

/// A game the player appeared in, with their line.
#[derive(Debug, Serialize, TS, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct PlayerLogGame {
    #[serde(flatten)]
    pub game: Game,
    pub line: GamePlayer,
}

/// One season of a player.
#[derive(Debug, Serialize, TS, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct PlayerSeason {
    /// As in `Season`.
    pub key: String,
    pub label: String,
    pub row: PlayerRow,
    /// The team's record in the games the player appeared in.
    pub wins: i32,
    pub losses: i32,
    /// Oldest first.
    pub games: Vec<PlayerLogGame>,
}

/// `GET /api/players/{id}`.
#[derive(Debug, Serialize, TS, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct PlayerDetail {
    pub id: u32,
    pub name: String,
    pub position: Option<String>,
    /// Most recent first, as in the report; only seasons the player appeared in.
    pub seasons: Vec<PlayerSeason>,
}

fn player_details(seasons: &[SeasonReport], points: &PeriodPoints) -> Vec<PlayerDetail> {
    let mut details: Vec<PlayerDetail> = Vec::new();
    for s in seasons {
        for row in &s.player_report.players {
            let mut log = Vec::new();
            let mut wins = 0;
            for g in &s.season.games {
                let Some(line) = g.players.iter().find(|p| p.player_id == row.id) else {
                    continue;
                };
                wins += i32::from(won(g));
                let no_points = Default::default();
                let game_points = points.get(g.id.as_str()).unwrap_or(&no_points);
                log.extend(
                    game_players(std::slice::from_ref(line), game_points, None)
                        .into_iter()
                        .map(|line| PlayerLogGame {
                            game: game(g),
                            line,
                        }),
                );
            }
            let season = PlayerSeason {
                key: s.season.key.clone(),
                label: s.season.label.clone(),
                row: row.clone(),
                wins,
                losses: log.len() as i32 - wins,
                games: log,
            };
            match details.iter_mut().find(|d| d.id == row.id) {
                Some(detail) => detail.seasons.push(season),
                None => details.push(PlayerDetail {
                    id: row.id,
                    name: row.name.clone(),
                    position: row.position.clone(),
                    seasons: vec![season],
                }),
            }
        }
    }
    details
}

fn game_detail(g: &load::Game) -> GameDetail {
    let replay = replay_game(g);
    let flow = flow(g);
    let (us, them) = game_sides(g, &flow);
    let points = points_by_period(g);
    GameDetail {
        game: game(g),
        replayed: replay.ok,
        replay_tolerance: REPLAY_TOLERANCE,
        flow,
        us,
        them,
        players: game_players(&g.players, &points, Some(&replay)),
        opponents: game_players(&g.opponent_players, &points, None),
    }
}

fn game(g: &load::Game) -> Game {
    let rated = ratings(&[g]);
    Game {
        id: g.id.clone(),
        starts_at: g.starts_at.to_string(),
        home: g.home,
        neutral: g.neutral,
        opponent: Opponent {
            id: g.opponent.id,
            abbreviation: g.opponent.abbreviation.clone(),
            name: g.opponent.name.clone(),
        },
        venue: g.venue.clone(),
        attendance: g.attendance,
        note: g.note.clone(),
        periods: g.periods,
        pts: g.pts,
        opp_pts: g.opp_pts,
        us_by_period: g.us_by_period.clone(),
        them_by_period: g.them_by_period.clone(),
        offense: rated.offense,
        defense: rated.defense,
    }
}

fn season(s: SeasonReport) -> Season {
    Season {
        key: s.season.key,
        year: s.season.year,
        r#type: s.season.season_type,
        label: s.season.label,
        ratings: s.season.ratings,
        games: s.season.games.iter().map(|g| game(g)).collect(),
        rolling: rolling_margins(&s.season.games),
        player_report: s.player_report,
    }
}

/// Every document the API serves, by path, as JSON.
pub fn documents(data: &Dataset) -> Result<Vec<(String, Vec<u8>)>> {
    let mut documents = Vec::new();
    for g in &data.games {
        documents.push((
            format!("/api/games/{}", g.id),
            serde_json::to_vec(&game_detail(g))?,
        ));
    }
    let (report, players, shots) = report(data)?;
    for player in &players {
        documents.push((
            format!("/api/players/{}", player.id),
            serde_json::to_vec(player)?,
        ));
    }
    documents.push(("/api/shots".to_string(), serde_json::to_vec(&shots)?));
    documents.push(("/api/report".to_string(), serde_json::to_vec(&report)?));
    Ok(documents)
}

/// The report, the page of every player in it, and each season's shot map
/// (`GET /api/shots`), most recent season first.
fn report(data: &Dataset) -> Result<(Report, Vec<PlayerDetail>, Vec<ShotMap>)> {
    let Computed {
        game_count,
        replayed_games,
        seasons,
        current,
        last_regular,
        latest_game,
        last_series,
        champion,
        points,
    } = build_report(data);
    let players = player_details(&seasons, &points);
    let shots = seasons
        .iter()
        .map(|s| shot_map(&s.season.key, &s.season.games))
        .collect();
    let now = current.map(|i| seasons[i].season.games.as_slice());
    let was = last_regular.map(|i| seasons[i].season.games.as_slice());
    let tz = new_york()?;

    let quarters = now.map(|now| quarters(now, was));
    let headline = current.map(|i| {
        headline(
            &seasons[i].season.ratings,
            last_regular.map(|i| &seasons[i].season.ratings),
            quarters.as_deref().unwrap_or_default(),
        )
    });
    let factors = now.zip(was).map(|(now, was)| factors(now, was));
    let situations = now.map(|now| situations(now, was, &tz)).transpose()?;
    let current_key = current.map(|i| seasons[i].season.key.clone());
    let last_regular_key = last_regular.map(|i| seasons[i].season.key.clone());
    let latest_game = latest_game.map(|g| {
        let mut top: Option<&load::PlayerGame> = None;
        for p in &g.players {
            if top.is_none_or(|t| p.pts > t.pts) {
                top = Some(p);
            }
        }
        LatestGame {
            game: game(g),
            top_scorer: top.map(|p| TopScorer {
                full_name: p.full_name.clone(),
                pts: p.pts,
            }),
        }
    });

    let report = Report {
        synced_at: data.synced_at.map(|t| t.to_string()),
        game_count,
        replayed_games,
        replay_tolerance: REPLAY_TOLERANCE,
        pair_min_seconds: PAIR_MIN_SECONDS,
        seasons: seasons.into_iter().map(season).collect(),
        current_key,
        last_regular_key,
        latest_game,
        headline,
        last_series,
        champion,
        quarters,
        factors,
        situations,
    };
    Ok((report, players, shots))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use jiff::Timestamp;
    use serde_json::Value;

    use super::*;
    use crate::report::load::{BoxScore, Dataset, Game as LoadGame, Opponent, PlayRow, PlayerGame};

    fn box_score(fgm: i32, fga: i32, fg3m: i32, fta: i32) -> BoxScore {
        BoxScore {
            fgm,
            fga,
            fg3m,
            fta,
            oreb: 10,
            dreb: 30,
            tov: 12,
            paint_pts: 44,
            fast_break_pts: 14,
            pts_off_tov: 16,
        }
    }

    fn player(id: u32, name: &str, starter: bool, minutes: i32, pts: i32) -> PlayerGame {
        PlayerGame {
            player_id: id,
            full_name: name.into(),
            position: Some("G".into()),
            starter,
            minutes,
            pts,
            fgm: pts / 2,
            fga: (pts / 2) + 4,
            ftm: 0,
            fta: 2,
            oreb: 1,
            dreb: 4,
            reb: 5,
            ast: 6,
            stl: 1,
            blk: 0,
            tov: 2,
            pf: 2,
            plus_minus: 4,
        }
    }

    fn play_shot(
        period: i32,
        clock_seconds: f64,
        shooter: u32,
        score_value: i32,
        points_attempted: i32,
        position: Option<(i16, i16)>,
    ) -> PlayRow {
        PlayRow {
            period,
            clock_seconds,
            type_text: "Jump Shot".into(),
            home_score: score_value,
            away_score: 0,
            players: [Some(shooter), None, None],
            score_value,
            shooting: true,
            points_attempted,
            position,
        }
    }

    fn sample_game(
        id: &str,
        season_year: i32,
        starts_at: &str,
        home: bool,
        (pts, opp_pts): (i32, i32),
        players: Vec<PlayerGame>,
        plays: Vec<PlayRow>,
    ) -> LoadGame {
        LoadGame {
            id: id.into(),
            season_year,
            season_type: 2,
            starts_at: starts_at.parse::<Timestamp>().unwrap(),
            home,
            neutral: false,
            opponent: Opponent {
                id: 2,
                abbreviation: "BOS".into(),
                name: "Boston Celtics".into(),
            },
            venue: Some("Madison Square Garden".into()),
            attendance: Some(19_812),
            note: None,
            periods: 4,
            pts,
            opp_pts,
            us: box_score(40, 84, 14, 20),
            them: box_score(36, 82, 11, 18),
            us_by_period: vec![28, 26, 30, pts - 84],
            them_by_period: vec![25, 24, 27, opp_pts - 76],
            players,
            opponent_players: vec![player(99, "Jaylen Brown", true, 36, opp_pts)],
            plays,
        }
    }

    fn parse_docs(data: &Dataset) -> HashMap<String, Value> {
        documents(data)
            .unwrap()
            .into_iter()
            .map(|(path, bytes)| (path, serde_json::from_slice(&bytes).unwrap()))
            .collect()
    }

    #[test]
    fn empty_dataset_produces_valid_report_and_empty_shots() {
        let docs = parse_docs(&Dataset {
            games: Vec::new(),
            synced_at: None,
        });
        assert_eq!(docs.len(), 2);
        assert_eq!(docs["/api/shots"], serde_json::json!([]));
        let report = &docs["/api/report"];
        assert_eq!(report["gameCount"], 0);
        assert_eq!(report["replayedGames"], 0);
        assert!(report["syncedAt"].is_null());
        assert!(report["currentKey"].is_null());
        assert!(report["lastRegularKey"].is_null());
        assert!(report["latestGame"].is_null());
        assert!(report["headline"].is_null());
        assert!(report["quarters"].is_null());
        assert!(report["factors"].is_null());
        assert!(report["situations"].is_null());
        assert_eq!(report["seasons"], serde_json::json!([]));
    }

    #[test]
    fn builds_report_game_player_and_shot_documents_across_seasons() {
        let synced: Timestamp = "2026-12-28T05:00:00Z".parse().unwrap();
        // Player 1's plays match their 5 box-score points; player 2 has no plays so pointsByPeriod is null.
        let g2026 = sample_game(
            "100",
            2026,
            "2026-03-01T00:30:00Z",
            true,
            (110, 102),
            vec![player(1, "Jalen Brunson", true, 36, 28)],
            vec![play_shot(1, 600.0, 1, 2, 2, Some((25, 10)))],
        );
        let g2027_1 = sample_game(
            "201",
            2027,
            "2026-11-01T00:30:00Z",
            true,
            (112, 105),
            vec![
                player(2, "Josh Hart", false, 30, 14),
                player(1, "Jalen Brunson", true, 36, 5),
            ],
            vec![
                play_shot(1, 650.0, 1, 2, 2, Some((24, 8))),
                play_shot(2, 400.0, 1, 3, 3, Some((42, 18))),
                // Backcourt heave outside half court: excluded from shot map counts.
                play_shot(2, 1.0, 1, 0, 3, Some((25, 70))),
                // Free throw (points_attempted = 0): excluded from shot map.
                play_shot(3, 300.0, 1, 0, 0, Some((25, 15))),
            ],
        );
        // Tie on top scorer (24 pts each): first in box-score order wins.
        let g2027_2 = sample_game(
            "202",
            2027,
            "2026-11-03T00:30:00Z",
            false,
            (98, 104),
            vec![
                player(1, "Jalen Brunson", true, 35, 24),
                player(2, "Josh Hart", true, 38, 24),
            ],
            vec![play_shot(1, 500.0, 99, 2, 2, Some((25, 12)))],
        );

        let docs = parse_docs(&Dataset {
            games: vec![g2026, g2027_1, g2027_2],
            synced_at: Some(synced),
        });

        for expected in [
            "/api/report",
            "/api/shots",
            "/api/games/100",
            "/api/games/201",
            "/api/games/202",
            "/api/players/1",
            "/api/players/2",
        ] {
            assert!(docs.contains_key(expected), "missing {expected}");
        }
        assert_eq!(docs.len(), 7);

        let report = &docs["/api/report"];
        assert_eq!(report["syncedAt"], "2026-12-28T05:00:00Z");
        assert_eq!(report["gameCount"], 3);
        assert_eq!(report["currentKey"], "2027:2");
        assert_eq!(report["lastRegularKey"], "2026:2");
        assert_eq!(report["seasons"][0]["key"], "2027:2");
        assert_eq!(report["seasons"][1]["key"], "2026:2");
        assert_eq!(report["latestGame"]["id"], "202");
        assert_eq!(
            report["latestGame"]["topScorer"]["fullName"],
            "Jalen Brunson"
        );
        assert_eq!(report["latestGame"]["topScorer"]["pts"], 24);
        assert!(report["factors"]["offense"].is_array());
        assert!(report["situations"].is_array());
        assert_eq!(report["quarters"].as_array().unwrap().len(), 4);

        let game = &docs["/api/games/201"];
        assert_eq!(game["id"], "201");
        // Starters sorted ahead of bench players.
        assert_eq!(game["players"][0]["id"], 1);
        assert_eq!(
            game["players"][0]["pointsByPeriod"],
            serde_json::json!([2, 3, 0, 0])
        );
        assert_eq!(game["players"][1]["id"], 2);
        assert!(game["players"][1]["pointsByPeriod"].is_null());
        assert_eq!(game["us"]["largestLead"], 5);
        assert_eq!(game["flow"][0]["us"], 0);
        assert_eq!(game["flow"][0]["them"], 0);

        let brunson = &docs["/api/players/1"];
        assert_eq!(brunson["name"], "Jalen Brunson");
        assert_eq!(brunson["seasons"].as_array().unwrap().len(), 2);
        assert_eq!(brunson["seasons"][0]["key"], "2027:2");
        assert_eq!(brunson["seasons"][0]["wins"], 1);
        assert_eq!(brunson["seasons"][0]["losses"], 1);
        assert_eq!(brunson["seasons"][1]["key"], "2026:2");
        assert_eq!(brunson["seasons"][1]["wins"], 1);
        assert_eq!(brunson["seasons"][1]["losses"], 0);

        // Shot map for 2027:2 has only the 2 half-court FGA (backcourt heave and FT excluded).
        let shots_2027 = &docs["/api/shots"][0];
        assert_eq!(shots_2027["key"], "2027:2");
        assert_eq!(shots_2027["attempts"], 2);
        assert_eq!(shots_2027["makes"], 2);
        assert_eq!(shots_2027["shots"].as_array().unwrap().len(), 2);
    }
}

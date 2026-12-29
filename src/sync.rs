use std::collections::{HashMap, HashSet};
use std::future::Future;

use anyhow::Result;
use sqlx::mysql::MySqlPool;
use sqlx::{MySql, QueryBuilder, Transaction};

use crate::config::TEAM_SLUG;
use crate::espn::{Espn, EspnHttpError, GameSummary, SeasonType};
use crate::report::dates::new_york;

/// Version of what `store_game` writes for a game. Raise it when a stored game
/// gains data that only ESPN can supply.
const STORE_FORMAT: u8 = 2;

#[derive(Debug, PartialEq, Eq)]
pub struct SyncResult {
    pub completed: usize,
    /// Games stored for the first time.
    pub added: usize,
    /// Games that were stored before and written again.
    pub updated: usize,
    /// Games that couldn't be fetched or stored; the next sync asks for them again.
    pub failed: usize,
}

/// A sync gives up at this many failed games: more than a few means ESPN or the database is down.
const MAX_FAILED_GAMES: usize = 3;

/// For a log line: text from ESPN, or an error quoting it, without control characters.
fn printable(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// ESPN corrects box scores and play-by-play for a while after the final
/// buzzer, so a game is fetched again on every sync until this long after its
/// start.
const SETTLE_HOURS: u8 = 36;

/// Stores every completed game of the current and previous season (regular
/// season and playoffs) that isn't in the database in the current
/// STORE_FORMAT, or that started within SETTLE_HOURS. Callers must not run two
/// syncs at once.
pub async fn sync_games(pool: &MySqlPool, espn: &Espn, log: impl Fn(&str)) -> Result<SyncResult> {
    let current = espn.schedule(TEAM_SLUG, None, SeasonType::Regular).await?;
    let year = current.season_year;
    let schedules = [
        (SeasonType::Regular, current),
        (
            SeasonType::Playoffs,
            espn.schedule(TEAM_SLUG, Some(year), SeasonType::Playoffs)
                .await?,
        ),
        (
            SeasonType::Regular,
            espn.schedule(TEAM_SLUG, Some(year - 1), SeasonType::Regular)
                .await?,
        ),
        (
            SeasonType::Playoffs,
            espn.schedule(TEAM_SLUG, Some(year - 1), SeasonType::Playoffs)
                .await?,
        ),
    ];
    let mut seen = HashSet::new();
    let listed: Vec<Listed> = schedules
        .into_iter()
        .flat_map(|(season_type, schedule)| {
            let season_year = schedule.season_year;
            schedule
                .completed_games
                .into_iter()
                .map(move |game| Listed {
                    id: game.id,
                    season_year,
                    season_type,
                    note: game.note,
                })
        })
        .filter(|game| seen.insert(game.id.clone()))
        .collect();

    // id -> whether the stored game can be left as it is.
    // MySQL types a comparison as a plain integer, so it's read as one.
    let stored: HashMap<String, bool> = sqlx::query_as::<_, (u64, i64)>(
        "SELECT id, store_format = ? AND starts_at <= UTC_TIMESTAMP() - INTERVAL ? HOUR FROM games",
    )
    .bind(STORE_FORMAT)
    .bind(SETTLE_HOURS)
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|(id, settled)| (id.to_string(), settled != 0))
    .collect();
    let to_fetch: Vec<&Listed> = listed
        .iter()
        .filter(|game| stored.get(&game.id) != Some(&true))
        .collect();
    log(&format!(
        "{} completed games, {} to fetch.",
        listed.len(),
        to_fetch.len()
    ));

    let new_york = new_york()?;
    let counts = sync_batch(
        &to_fetch,
        &stored,
        |listed| async {
            let Some(game) = fetch_game(espn, listed).await? else {
                return Ok(None);
            };
            if !game.completed {
                return Ok(None);
            }
            store_game(pool, &game).await?;
            Ok(Some(format!(
                "{} {} {} at {} {}",
                game.starts_at
                    .to_zoned(new_york.clone())
                    .strftime("%Y-%m-%d"),
                game.away.abbreviation,
                game.away_score,
                game.home.abbreviation,
                game.home_score
            )))
        },
        &log,
    )
    .await?;
    sqlx::query(
        "INSERT INTO sync_status (id, checked_at) VALUES (1, UTC_TIMESTAMP())
         ON DUPLICATE KEY UPDATE checked_at = VALUES(checked_at)",
    )
    .execute(pool)
    .await?;
    Ok(SyncResult {
        completed: listed.len(),
        added: counts.added,
        updated: counts.updated,
        failed: counts.failed,
    })
}

#[derive(Debug, Default, PartialEq, Eq)]
struct BatchCounts {
    added: usize,
    updated: usize,
    failed: usize,
}

/// Runs `sync_one` for each listed game, logging skips and up to
/// `MAX_FAILED_GAMES - 1` per-game failures before aborting.
async fn sync_batch<'a, F, Fut>(
    to_fetch: &[&'a Listed],
    stored: &HashMap<String, bool>,
    mut sync_one: F,
    log: impl Fn(&str),
) -> Result<BatchCounts>
where
    F: FnMut(&'a Listed) -> Fut,
    Fut: Future<Output = Result<Option<String>>>,
{
    let mut counts = BatchCounts::default();
    for &listed in to_fetch {
        let id = &listed.id;
        match sync_one(listed).await {
            Ok(Some(summary)) => {
                let verb = if stored.contains_key(id) {
                    counts.updated += 1;
                    "Updated"
                } else {
                    counts.added += 1;
                    "Stored"
                };
                log(&printable(&format!("{verb} {summary}")));
            }
            Ok(None) => {
                if !stored.contains_key(id) {
                    log(&format!("Skipped game {id}: ESPN has no data for it."));
                }
            }
            Err(error) => {
                // One game ESPN serves in a form that can't be read or stored
                // must not keep the games after it out.
                counts.failed += 1;
                if counts.failed >= MAX_FAILED_GAMES {
                    return Err(error);
                }
                log(&format!(
                    "Failed game {id}: {}",
                    printable(&format!("{error:#}"))
                ));
            }
        }
    }
    Ok(counts)
}

/// The game from ESPN's site API, or from its core API when the summary
/// answers 404; None when neither has it.
async fn fetch_game(espn: &Espn, listed: &Listed) -> Result<Option<GameSummary>> {
    let id = &listed.id;
    match espn.game_summary(id).await {
        Ok(game) => Ok(Some(game)),
        Err(error) if is_not_found(&error) => match espn
            .core_game_summary(
                id,
                listed.season_year.into(),
                listed.season_type.as_u8().into(),
                listed.note.clone(),
            )
            .await
        {
            Ok(game) => Ok(Some(game)),
            Err(error) if is_not_found(&error) => Ok(None),
            Err(error) => Err(error),
        },
        Err(error) => Err(error),
    }
}

/// When a sync last ran to the end, ISO 8601 in UTC.
pub async fn checked_at(pool: &MySqlPool) -> Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT DATE_FORMAT(checked_at, '%Y-%m-%dT%H:%i:%sZ') FROM sync_status WHERE id = 1",
    )
    .fetch_optional(pool)
    .await?)
}

/// A completed game as a schedule lists it.
struct Listed {
    id: String,
    season_year: i32,
    season_type: SeasonType,
    note: Option<String>,
}

fn is_not_found(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<EspnHttpError>()
        .is_some_and(|e| e.status == 404)
}

/// One transaction per game; a failure leaves nothing of the game behind.
async fn store_game(pool: &MySqlPool, game: &GameSummary) -> Result<()> {
    let game_id: u64 = game.id.parse()?;
    let mut tx = pool.begin().await?;
    for team in [&game.home, &game.away] {
        sqlx::query(
            "INSERT INTO teams (id, abbreviation, display_name, short_name) VALUES (?, ?, ?, ?)
             ON DUPLICATE KEY UPDATE abbreviation = VALUES(abbreviation), display_name = VALUES(display_name), short_name = VALUES(short_name)",
        )
        .bind(team.id)
        .bind(&team.abbreviation)
        .bind(&team.display_name)
        .bind(&team.short_name)
        .execute(&mut *tx)
        .await?;
    }
    if !game.player_boxes.is_empty() {
        let mut q = QueryBuilder::<MySql>::new("INSERT INTO players (id, full_name, position) ");
        q.push_values(&game.player_boxes, |mut row, p| {
            row.push_bind(p.player_id)
                .push_bind(&p.full_name)
                .push_bind(&p.position);
        });
        q.push(
            " ON DUPLICATE KEY UPDATE full_name = VALUES(full_name), position = VALUES(position)",
        );
        q.build().execute(&mut *tx).await?;
    }
    sqlx::query("DELETE FROM games WHERE id = ?")
        .bind(game_id)
        .execute(&mut *tx)
        .await?;
    let period_count = game
        .periods
        .iter()
        .map(|p| p.period)
        .max()
        .unwrap_or(0)
        .max(4);
    sqlx::query(
        "INSERT INTO games (id, season_year, season_type, starts_at, home_team_id, away_team_id, home_score, away_score, periods, venue, note, synced_at, neutral, attendance, store_format)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, UTC_TIMESTAMP(), ?, ?, ?)",
    )
    .bind(game_id)
    .bind(game.season_year)
    .bind(game.season_type)
    .bind(game.starts_at.strftime("%Y-%m-%d %H:%M:%S").to_string())
    .bind(game.home.id)
    .bind(game.away.id)
    .bind(game.home_score)
    .bind(game.away_score)
    .bind(period_count)
    .bind(&game.venue)
    .bind(&game.note)
    .bind(game.neutral)
    .bind(game.attendance)
    .bind(STORE_FORMAT)
    .execute(&mut *tx)
    .await?;

    insert(
        &mut tx,
        "game_team_stats (game_id, team_id, pts, fgm, fga, fg3m, fg3a, ftm, fta, oreb, dreb, ast, stl, blk, tov, paint_pts, fast_break_pts, pts_off_tov)",
        &game.team_boxes,
        |mut row, t| {
            row.push_bind(game_id).push_bind(t.team_id).push_bind(t.pts).push_bind(t.fgm).push_bind(t.fga);
            row.push_bind(t.fg3m).push_bind(t.fg3a).push_bind(t.ftm).push_bind(t.fta).push_bind(t.oreb);
            row.push_bind(t.dreb).push_bind(t.ast).push_bind(t.stl).push_bind(t.blk).push_bind(t.tov);
            row.push_bind(t.paint_pts).push_bind(t.fast_break_pts).push_bind(t.pts_off_tov);
        },
    )
    .await?;
    insert(
        &mut tx,
        "game_periods (game_id, team_id, period, pts)",
        &game.periods,
        |mut row, p| {
            row.push_bind(game_id)
                .push_bind(p.team_id)
                .push_bind(p.period)
                .push_bind(p.pts);
        },
    )
    .await?;
    insert(
        &mut tx,
        "game_players (game_id, player_id, team_id, starter, minutes, pts, fgm, fga, fg3m, fg3a, ftm, fta, oreb, dreb, ast, stl, blk, tov, pf, plus_minus)",
        &game.player_boxes,
        |mut row, p| {
            row.push_bind(game_id).push_bind(p.player_id).push_bind(p.team_id).push_bind(p.starter);
            row.push_bind(p.minutes).push_bind(p.pts).push_bind(p.fgm).push_bind(p.fga).push_bind(p.fg3m);
            row.push_bind(p.fg3a).push_bind(p.ftm).push_bind(p.fta).push_bind(p.oreb).push_bind(p.dreb);
            row.push_bind(p.ast).push_bind(p.stl).push_bind(p.blk).push_bind(p.tov).push_bind(p.pf);
            row.push_bind(p.plus_minus);
        },
    )
    .await?;
    let plays: Vec<_> = game.plays.iter().enumerate().collect();
    insert(
        &mut tx,
        "plays (game_id, ord, period, clock_s, type_text, team_id, home_score, away_score, text, player1_id, player2_id, player3_id, shooting, score_value, points_attempted, x, y)",
        &plays,
        |mut row, (i, p)| {
            row.push_bind(game_id).push_bind(*i as i64).push_bind(p.period).push_bind(p.clock_seconds);
            row.push_bind(&p.type_text).push_bind(p.team_id).push_bind(p.home_score).push_bind(p.away_score);
            row.push_bind(&p.text).push_bind(p.players[0]).push_bind(p.players[1]).push_bind(p.players[2]);
            row.push_bind(p.shooting).push_bind(p.score_value).push_bind(p.points_attempted);
            row.push_bind(p.position.map(|c| c.0)).push_bind(p.position.map(|c| c.1));
        },
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

async fn insert<'a, T>(
    tx: &mut Transaction<'_, MySql>,
    table_and_columns: &'static str,
    rows: &'a [T],
    push_row: impl FnMut(sqlx::query_builder::Separated<'_, MySql, &'static str>, &'a T),
) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut q = QueryBuilder::<MySql>::new("INSERT INTO ");
    q.push(table_and_columns).push(" ");
    q.push_values(rows, push_row);
    q.build().execute(&mut **tx).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use anyhow::anyhow;

    use super::*;

    fn listed(id: &str) -> Listed {
        Listed {
            id: id.into(),
            season_year: 2027,
            season_type: SeasonType::Regular,
            note: None,
        }
    }

    #[tokio::test]
    async fn a_game_that_cant_be_read_doesnt_keep_the_games_after_it_out() {
        let games = [listed("1"), listed("2"), listed("3")];
        let refs: Vec<&Listed> = games.iter().collect();
        let stored = HashMap::from([("3".to_string(), false)]);
        let logs = RefCell::new(Vec::new());
        let counts = sync_batch(
            &refs,
            &stored,
            |g| {
                let id = g.id.clone();
                async move {
                    if id == "1" {
                        return Err(anyhow!("bad\n\x1b[31mjson"));
                    }
                    Ok(Some(format!("game {id}")))
                }
            },
            |line| logs.borrow_mut().push(line.to_string()),
        )
        .await
        .unwrap();
        assert_eq!(
            counts,
            BatchCounts {
                added: 1,
                updated: 1,
                failed: 1
            }
        );
        let logs = logs.into_inner();
        assert_eq!(logs.len(), 3);
        assert!(logs[0].starts_with("Failed game 1: bad"));
        assert!(!logs[0].chars().any(char::is_control));
        assert_eq!(logs[1], "Stored game 2");
        assert_eq!(logs[2], "Updated game 3");
    }

    #[tokio::test]
    async fn a_sync_gives_up_when_several_games_fail() {
        let games = [listed("1"), listed("2"), listed("3"), listed("4")];
        let refs: Vec<&Listed> = games.iter().collect();
        let seen = RefCell::new(Vec::new());
        let err = sync_batch(
            &refs,
            &HashMap::new(),
            |g| {
                let id = g.id.clone();
                seen.borrow_mut().push(id);
                async { Err(anyhow!("upstream down")) }
            },
            |_| {},
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("upstream down"));
        assert_eq!(seen.into_inner(), vec!["1", "2", "3"]);
    }
}

mod api;
mod config;
mod db;
mod espn;
mod espn_core;
mod export;
#[cfg(test)]
mod openapi;
mod rate_limit;
mod report;
mod server;
mod sync;

use std::path::PathBuf;

use anyhow::{Result, bail};

use crate::server::BackgroundSync;

const USAGE: &str = "usage: knicks serve [--no-sync] | migrate | sync | export <file.html>";

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Serve(BackgroundSync),
    Migrate,
    Sync,
    Export(PathBuf),
}

fn parse_command(args: &[String]) -> Result<Command> {
    match args {
        [cmd] if cmd == "serve" => Ok(Command::Serve(BackgroundSync::Enabled)),
        [cmd, flag] if cmd == "serve" && flag == "--no-sync" => {
            Ok(Command::Serve(BackgroundSync::Disabled))
        }
        [cmd] if cmd == "migrate" => Ok(Command::Migrate),
        [cmd] if cmd == "sync" => Ok(Command::Sync),
        [cmd, to] if cmd == "export" => Ok(Command::Export(PathBuf::from(to))),
        _ => bail!(USAGE),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = parse_command(&args)?;
    let config = config::Config::load()?;
    match command {
        Command::Serve(background_sync) => {
            server::serve(
                &config,
                db::pool(&config.database_url).await?,
                background_sync,
            )
            .await?;
        }
        Command::Migrate => {
            db::migrate(&config.database_url).await?;
            println!("Schema is up to date.");
        }
        Command::Sync => {
            let pool = db::pool(&config.database_url).await?;
            let result =
                sync::sync_games(&pool, &espn::Espn::new()?, |line| println!("{line}")).await;
            pool.close().await;
            let result = result?;
            println!(
                "Done. {} new games, {} updated, {} failed, {} completed games in total.",
                result.added, result.updated, result.failed, result.completed
            );
            if result.failed > 0 {
                bail!("{} game(s) failed to sync", result.failed);
            }
        }
        Command::Export(to) => {
            let pool = db::pool(&config.database_url).await?;
            let result = export::export(&pool, &to).await;
            pool.close().await;
            result?;
            println!("Wrote {}.", to.display());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Command> {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        parse_command(&owned)
    }

    #[test]
    fn parses_cli_commands() {
        assert_eq!(
            parse(&["serve"]).unwrap(),
            Command::Serve(BackgroundSync::Enabled)
        );
        assert_eq!(
            parse(&["serve", "--no-sync"]).unwrap(),
            Command::Serve(BackgroundSync::Disabled)
        );
        assert_eq!(parse(&["migrate"]).unwrap(), Command::Migrate);
        assert_eq!(parse(&["sync"]).unwrap(), Command::Sync);
        assert_eq!(
            parse(&["export", "knicks.html"]).unwrap(),
            Command::Export(PathBuf::from("knicks.html"))
        );
    }

    #[test]
    fn rejects_invalid_cli_arguments() {
        for bad in [
            &[][..],
            &["serve", "--unknown"],
            &["serve", "--no-sync", "extra"],
            &["export"],
            &["export", "a.html", "b.html"],
            &["migrate", "extra"],
            &["unknown"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }
}

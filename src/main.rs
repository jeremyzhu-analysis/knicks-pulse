mod api;
mod config;
mod db;
mod espn;
mod espn_core;
mod export;
#[cfg(test)]
mod openapi;
mod report;
mod server;
mod sync;
mod tunnel;

use anyhow::{Result, bail};

const USAGE: &str =
    "usage: knicks serve | migrate | sync | export <file.html> | tunnel [cloudflared options]";

#[tokio::main]
async fn main() -> Result<()> {
    let config = config::Config::load()?;
    match std::env::args().nth(1).as_deref() {
        Some("serve") => server::serve(&config, db::pool(&config.database_url).await?).await?,
        Some("migrate") => {
            db::migrate(&config.database_url).await?;
            println!("Schema is up to date.");
        }
        Some("sync") => {
            let pool = db::pool(&config.database_url).await?;
            let result =
                sync::sync_games(&pool, &espn::Espn::new()?, |line| println!("{line}")).await;
            pool.close().await;
            let result = result?;
            println!(
                "Done. {} new games, {} updated, {} completed games in total.",
                result.added, result.updated, result.completed
            );
        }
        Some("export") => {
            let Some(to) = std::env::args().nth(2) else {
                bail!(USAGE);
            };
            let pool = db::pool(&config.database_url).await?;
            let result = export::export(&pool, std::path::Path::new(&to)).await;
            pool.close().await;
            result?;
            println!("Wrote {to}.");
        }
        Some("tunnel") => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            tunnel::run(&config, &args)?;
        }
        _ => bail!(USAGE),
    }
    Ok(())
}

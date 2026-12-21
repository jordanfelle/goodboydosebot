use std::time::Duration;

use anyhow::{Context, Result};
use chrono::Utc;
use goodboydosebot::bot::{TgNotifier, on_callback};
use goodboydosebot::db::Db;
use goodboydosebot::scheduler::tick;
use teloxide::adaptors::throttle::Limits;
use teloxide::prelude::*;
use tracing_subscriber::EnvFilter;

const TICK_EVERY: Duration = Duration::from_secs(30);

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let token = std::env::var("TELEGRAM_BOT_TOKEN").context("TELEGRAM_BOT_TOKEN is not set")?;
    let db_path =
        std::env::var("DATABASE_PATH").unwrap_or_else(|_| "sqlite:/data/goodboydosebot.db".into());
    let db = Db::open(&db_path).await?;

    let bot = Bot::new(token).throttle(Limits::default());

    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
    let ticker = {
        let (db, notifier) = (db.clone(), TgNotifier { bot: bot.clone() });
        tokio::spawn(async move {
            let mut every = tokio::time::interval(TICK_EVERY);
            every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = every.tick() => {}
                    _ = stop_rx.changed() => break,
                }
                // A tick that has started always finishes, so a restart never lands between a claim and its send.
                if let Err(e) = tick(&db, &notifier, Utc::now()).await {
                    tracing::error!(error = %e, "tick failed");
                }
            }
        })
    };

    let handler = Update::filter_callback_query().endpoint(on_callback);
    tracing::info!("goodboydosebot started");
    Dispatcher::builder(bot, handler)
        .dependencies(dptree::deps![db])
        .enable_ctrlc_handler()
        .build()
        .dispatch()
        .await;
    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(20), ticker).await;
    Ok(())
}

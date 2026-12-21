# GoodBoyDoseBot

A Telegram bot that reminds you to take your pills, nudges you until you do, and if you still haven't, warns you and
then tells a friend you picked.

- Pick how many times a day, at which times, and how long until it escalates (e.g. every day at 7:00, escalate after 3 hours).
- Buttons on every reminder: **Taken**, **Snooze 15m**, **Skip**. It re-pings every 30 minutes until you answer.
- Before the bot messages your buddy it warns you first, so you can still stop it. Unless you turn the warning off.
- Your buddy has to accept first (by `@username` if they already use the bot, or through a single-use invite link). Nobody is added without agreeing.
- `/deleteme` removes all your data from the live database. Nightly snapshots (see `BACKUP_DIR`) are not rewritten and age out after 7 days, plus whatever retention your own backup tool adds.

Written in Rust with SQLite. Self-hostable, one small container.

## Run it

1. Create a bot with [@BotFather](https://t.me/BotFather) (`/newbot`) and copy the token.
2. Start the container:

   ```sh
   docker run -d --name goodboydosebot --restart unless-stopped \
     -e TELEGRAM_BOT_TOKEN=123456:abc... \
     -v ./data:/data \
     ghcr.io/jordanfelle/goodboydosebot:latest
   ```

   The container runs as uid 1000, so `./data` must be writable by it. The bot uses long polling: no open port or
   HTTPS endpoint is needed.

| Variable | Default | Meaning |
| --- | --- | --- |
| `TELEGRAM_BOT_TOKEN` | required | Token from BotFather. Never logged. |
| `DATABASE_PATH` | `sqlite:/data/goodboydosebot.db` | SQLite file (created and migrated on start). |
| `BACKUP_DIR` | `/data/backup` | A consistent copy of the database is written here every 24 h; the newest 7 are kept. Back up this folder rather than the live file. |
| `RUST_LOG` | `info` | Log filter. |

The bot sets its own command menu on start. If you prefer to set it by hand in BotFather (`/setcommands`):

```text
start - Wake up the good boy and set up your schedule
new - Add a new treat schedule (times, escalation, buddy)
treat - Log a dose as taken right now
snooze - Delay your next reminder (10, 15, or 30 min)
schedule - View or edit your daily treat times
bowl - Check today's doses (taken vs. pending)
streak - See how many days you've been a good boy
pause - Temporarily quiet reminders (travel/nap mode)
resume - Turn reminders back on
buddies - Add, list or remove your buddies
timezone - Change your timezone
deleteme - Delete all your data
help - What I can do
```

## Develop

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

The dose state machine is a pure function (`logic::next_action`) and the chat flow (`flow::handle`) has no Telegram
types, so both are tested without a network. Every state change is a conditional SQL update, so a restart or an
overlapping tick never sends a message twice.

## Privacy

Only what is needed is stored: your Telegram id, chat id, username, timezone and your schedules and dose history.
The schedule name is free text you choose; it does not have to be a medication name. Deleting your account does not rewrite existing backup copies: snapshots are kept for 7 days, and a host that backs up the snapshot folder keeps them as long as its own retention says. Self-hosters who need immediate erasure should delete the files in `BACKUP_DIR` and in their backups too.

## License

AGPL-3.0, see [LICENSE](LICENSE).

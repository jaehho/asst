//! asstd: keeps tasks in sync with the CalDAV server, raises reminders, and
//! serves `dev.jaeho.Asst1` to the CLI, the window and quick add.

mod daemon;
mod follow;
mod github;
mod location;
mod reminders;
mod service;
mod system;

use anyhow::Context;
use asst_core::api::{BUS_NAME, OBJECT_PATH};
use asst_core::config::{self, Config};
use asst_core::store::Store;
use tokio::task::{JoinError, JoinSet};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut log = env_logger::Builder::new();
    // zbus logs every method call at info; only asst's own lines are news.
    log.filter_level(log::LevelFilter::Warn)
        .filter_module("asstd", log::LevelFilter::Info)
        .filter_module("asst_core", log::LevelFilter::Info)
        .parse_env("ASST_LOG");
    if std::env::var_os("JOURNAL_STREAM").is_some() {
        log.format_timestamp(None);
    }
    log.init();

    let config = Config::load()?;
    let zone = asst_core::time::local_zone();
    let dir = config::state_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let store = Store::open(&dir.join("asst.db"), zone).context("opening the task cache")?;
    let (daemon, events) = daemon::Daemon::new(config, store, zone);

    let conn = zbus::connection::Builder::session()
        .name(BUS_NAME)
        .serve_at(
            OBJECT_PATH,
            service::Service {
                daemon: daemon.clone(),
            },
        )
        .build()
        .await
        .with_context(|| {
            format!("claiming {BUS_NAME} on the session bus (is asstd already running?)")
        })?;
    log::info!("serving {BUS_NAME} in {}", zone.name());

    let mut loops = JoinSet::new();
    loops.spawn(service::pump(conn.clone(), events));
    loops.spawn(daemon.clone().sync_loop());
    loops.spawn(reminders::run(daemon.clone(), conn.clone()));
    loops.spawn(location::run(daemon.clone(), conn.clone()));
    loops.spawn(system::run(daemon.clone()));
    loops.spawn(github::run(daemon.clone()));

    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
        // Without `flush`, which could meet what the loop did. The edits it
        // would push are in the cache for the next start.
        e = first_panic(&mut loops) => anyhow::bail!("a background loop failed: {e}"),
    }
    log::info!("stopping");
    daemon.flush().await;
    Ok(())
}

/// Waits for a loop to panic. asstd ends then, and systemd starts it again:
/// without the loop it would answer on the bus as if well, and not sync or
/// not ring. A loop that returns has logged why it has nothing to do here.
async fn first_panic(loops: &mut JoinSet<()>) -> JoinError {
    while let Some(ended) = loops.join_next().await {
        if let Err(e) = ended {
            return e;
        }
    }
    std::future::pending().await
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::task::JoinSet;
    use tokio::time::timeout;

    /// #84: the others kept asstd up with no reminders.
    #[tokio::test]
    async fn a_loop_that_panics_ends_asstd_and_one_that_returns_does_not() {
        let wait = Duration::from_millis(50);
        let mut loops = JoinSet::new();
        loops.spawn(async {});
        loops.spawn(std::future::pending());
        let ended = timeout(wait, super::first_panic(&mut loops)).await;
        assert!(ended.is_err(), "one returned, one runs");
        loops.spawn(async { panic!("made up") });
        let ended = timeout(wait, super::first_panic(&mut loops)).await;
        assert!(ended.unwrap().is_panic());

        let mut returned = JoinSet::new();
        returned.spawn(async {});
        let ended = timeout(wait, super::first_panic(&mut returned)).await;
        assert!(ended.is_err(), "none is left to panic");
    }

    /// `window.toml` is the window's: it writes the file whole and keeps
    /// the archive, the order and the icons in it. The daemon names neither
    /// the file nor the helpers that read it, so what it learns about a
    /// repo (archived, renamed) is reported and never written there.
    #[test]
    fn the_daemon_never_names_the_windows_file() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut seen = 0;
        for entry in std::fs::read_dir(&src).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|e| e != "rs") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            let code = text.split("\n#[cfg(test)]\nmod ").next().unwrap();
            seen += 1;
            for word in [
                "window.toml",
                "window_path",
                "archived_in_window",
                "archived_lists",
            ] {
                assert!(!code.contains(word), "{} names {word}", path.display());
            }
        }
        assert!(seen >= 8, "the sources were found");
    }
}

//! asstd: keeps tasks in sync with the CalDAV server, raises reminders, and
//! serves `dev.jaeho.Asst1` to the CLI, the window and quick add.

mod daemon;
mod fault;
mod follow;
mod github;
mod location;
mod order;
mod reminders;
mod service;
mod system;

use std::sync::Arc;

use anyhow::Context;
use asst_core::api::{BUS_NAME, OBJECT_PATH};
use asst_core::config::{self, Config};
use asst_core::store::Store;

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
    let note = dir.join("fault.json");
    let last_fault = fault::last(&note);
    fault::end_on_panic(note);
    let store = Store::open(&dir.join("asst.db"), zone).context("opening the task cache")?;
    let (daemon, events) = daemon::Daemon::new(config, store, zone);
    daemon.set_last_fault(last_fault);

    let service = service::Service {
        daemon: daemon.clone(),
    };
    let conn = zbus::connection::Builder::session()
        .name(BUS_NAME)
        .serve_at(OBJECT_PATH, order::InOrder(Arc::new(service)))
        .build()
        .await
        .with_context(|| {
            format!("claiming {BUS_NAME} on the session bus (is asstd already running?)")
        })?;
    log::info!("serving {BUS_NAME} in {}", zone.name());

    tokio::spawn(service::pump(conn.clone(), events));
    tokio::spawn(daemon.clone().sync_loop());
    tokio::spawn(reminders::run(daemon.clone(), conn.clone()));
    tokio::spawn(location::run(daemon.clone(), conn.clone()));
    tokio::spawn(system::run(daemon.clone()));
    tokio::spawn(github::run(daemon.clone()));

    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    log::info!("stopping");
    daemon.flush().await;
    Ok(())
}

#[cfg(test)]
mod tests {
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

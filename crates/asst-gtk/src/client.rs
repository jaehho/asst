//! Calls to asstd. They run on relm4's tokio runtime; results come back to
//! the GTK thread as command outputs.

use asst_core::api::{
    AddSpec, Added, AsstProxy, BlockRange, BlockView, Change, EventView, LinkView, ListChange,
    ListSpec, ListView, Settings, SettingsChange, StatusView, TaskView, TrackIngested,
};
use asst_core::store::Query;

use crate::model::LinkEdit;
use serde::de::DeserializeOwned;
use tokio::sync::{OnceCell, RwLock};

/// asstd works on the calls it has side by side, so of two sent together
/// either can land last. A change to a task waits here for the answers to
/// those before it. Completes and deletes, each of its own task, wait for
/// the others but not for one another.
static TURN: RwLock<()> = RwLock::const_new(());

static PROXY: OnceCell<AsstProxy<'static>> = OnceCell::const_new();

pub type Result<T> = std::result::Result<T, String>;

pub async fn proxy() -> Result<AsstProxy<'static>> {
    PROXY
        .get_or_try_init(|| async {
            let conn = zbus::Connection::session().await?;
            AsstProxy::new(&conn).await
        })
        .await
        .cloned()
        .map_err(|e| describe(&e))
}

/// A D-Bus error as a sentence: the daemon's own message when it sent one.
pub fn describe(e: &zbus::Error) -> String {
    match e {
        zbus::Error::FDO(fdo) if matches!(**fdo, zbus::fdo::Error::ServiceUnknown(_)) => {
            "asstd is not running (systemctl --user start asstd)".into()
        }
        other => asst_core::api::reply_text(other).unwrap_or_else(|| other.to_string()),
    }
}

fn json<T: DeserializeOwned>(r: zbus::Result<String>) -> Result<T> {
    let raw = r.map_err(|e| describe(&e))?;
    serde_json::from_str(&raw).map_err(|e| format!("unexpected answer from asstd: {e}"))
}

pub async fn status() -> Result<StatusView> {
    json(proxy().await?.status().await)
}

pub async fn lists() -> Result<Vec<ListView>> {
    json(proxy().await?.lists().await)
}

pub async fn links() -> Result<Vec<LinkView>> {
    json(proxy().await?.links().await)
}

/// Do what a list dialog's repo field asked of the list's tie: a sentence
/// for a toast, empty when nothing changed.
pub async fn link_edit(list: &str, edit: &LinkEdit) -> Result<String> {
    let proxy = proxy().await?;
    let unlink = |repo: String| {
        let proxy = proxy.clone();
        async move { proxy.unlink(&repo).await.map_err(|e| describe(&e)) }
    };
    match edit {
        LinkEdit::Keep => Ok(String::new()),
        LinkEdit::Unlink(repo) => {
            unlink(repo.clone()).await?;
            Ok(format!("Unlinked {repo}"))
        }
        LinkEdit::Link(repo) => {
            proxy.link(list, repo).await.map_err(|e| describe(&e))?;
            Ok(format!("Linked to {repo}"))
        }
        LinkEdit::Move { from, to } => {
            unlink(from.clone()).await?;
            proxy.link(list, to).await.map_err(|e| describe(&e))?;
            Ok(format!("Linked to {to}"))
        }
    }
}

pub async fn tasks(q: &Query) -> Result<Vec<TaskView>> {
    json(
        proxy()
            .await?
            .tasks(&serde_json::to_string(q).expect("query serializes"))
            .await,
    )
}

pub async fn blocks(range: BlockRange) -> Result<Vec<BlockView>> {
    json(
        proxy()
            .await?
            .blocks(&serde_json::to_string(&range).expect("range serializes"))
            .await,
    )
}

pub async fn events(day: chrono::NaiveDate) -> Result<Vec<EventView>> {
    json(proxy().await?.events(&day.to_string()).await)
}

pub async fn track_ingest(date: &str) -> Result<TrackIngested> {
    json(proxy().await?.track_ingest(date).await)
}

pub async fn add(spec: &AddSpec) -> Result<Added> {
    let _turn = TURN.write().await;
    json(
        proxy()
            .await?
            .add(&serde_json::to_string(spec).expect("spec serializes"))
            .await,
    )
}

pub async fn edit(id: &str, change: &Change) -> Result<TaskView> {
    let _turn = TURN.write().await;
    json(
        proxy()
            .await?
            .edit(
                id,
                &serde_json::to_string(change).expect("change serializes"),
            )
            .await,
    )
}

pub async fn complete(id: &str) -> Result<TaskView> {
    let _turn = TURN.read().await;
    json(proxy().await?.complete(id).await)
}

pub async fn reopen(id: &str) -> Result<TaskView> {
    let _turn = TURN.write().await;
    json(proxy().await?.reopen(id).await)
}

/// Ring the task's reminder again at `at`.
pub async fn snooze(id: &str, at: chrono::DateTime<chrono::Utc>) -> Result<()> {
    proxy()
        .await?
        .snooze(id, &at.to_rfc3339())
        .await
        .map_err(|e| describe(&e))
}

pub async fn delete(id: &str) -> Result<()> {
    let _turn = TURN.read().await;
    proxy().await?.delete(id).await.map_err(|e| describe(&e))
}

/// The changes sent before this are all answered.
pub async fn settled() {
    let _turn = TURN.write().await;
}

pub async fn sync() -> Result<()> {
    proxy()
        .await?
        .sync()
        .await
        .map(|_| ())
        .map_err(|e| describe(&e))
}

pub async fn get(id: &str) -> Result<TaskView> {
    json(proxy().await?.get(id).await)
}

pub async fn duplicate(id: &str) -> Result<TaskView> {
    let _turn = TURN.write().await;
    json(proxy().await?.duplicate(id).await)
}

pub async fn publish(id: &str) -> Result<TaskView> {
    json(proxy().await?.publish(id).await)
}

pub async fn create_list(spec: &ListSpec) -> Result<ListView> {
    json(
        proxy()
            .await?
            .create_list(&serde_json::to_string(spec).expect("spec serializes"))
            .await,
    )
}

pub async fn update_list(href: &str, change: &ListChange) -> Result<ListView> {
    json(
        proxy()
            .await?
            .update_list(
                href,
                &serde_json::to_string(change).expect("change serializes"),
            )
            .await,
    )
}

/// A list's completed tasks, or every list's → how many went.
pub async fn delete_completed(list: Option<&str>) -> Result<u32> {
    let _turn = TURN.write().await;
    proxy()
        .await?
        .delete_completed(list.unwrap_or(""))
        .await
        .map_err(|e| describe(&e))
}

/// A task's iCalendar object, as asst would send it.
pub async fn ics(id: &str) -> Result<String> {
    proxy().await?.ics(id).await.map_err(|e| describe(&e))
}

pub async fn delete_list(href: &str) -> Result<()> {
    // A task on its way out of the list is not to go with it. The delete
    // itself asks the server, which is too long to hold the others back.
    settled().await;
    proxy()
        .await?
        .delete_list(href)
        .await
        .map_err(|e| describe(&e))
}

pub async fn settings() -> Result<Settings> {
    json(proxy().await?.settings().await)
}

pub async fn set_settings(change: &SettingsChange) -> Result<Settings> {
    json(
        proxy()
            .await?
            .set_settings(&serde_json::to_string(change).expect("change serializes"))
            .await,
    )
}

pub async fn login(server: &str) -> Result<String> {
    proxy().await?.login(server).await.map_err(|e| describe(&e))
}

pub async fn logout() -> Result<()> {
    proxy().await?.logout().await.map_err(|e| describe(&e))
}

/// Run a daemon call from GTK code outside a component: on relm4's tokio
/// runtime (zbus needs it), answered back on the main loop.
pub fn call<T: Send + 'static>(
    fut: impl std::future::Future<Output = T> + Send + 'static,
    done: impl FnOnce(T) + 'static,
) {
    let handle = relm4::spawn(fut);
    relm4::gtk::glib::spawn_future_local(async move {
        if let Ok(v) = handle.await {
            done(v);
        }
    });
}

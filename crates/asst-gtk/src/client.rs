//! Calls to asstd. They run on relm4's tokio runtime; results come back to
//! the GTK thread as command outputs.

use asst_core::api::{
    self, AddSpec, Added, AsstProxy, BlockRange, BlockView, Change, EventView, LinkView,
    ListChange, ListSpec, ListView, RestoredNotes, Settings, SettingsChange, StatusView, TaskView,
    TrackIngested,
};
use asst_core::store::{Query, StoreError};

use crate::model::LinkEdit;
use futures_util::FutureExt;
use futures_util::future::maybe_done;
use serde::de::DeserializeOwned;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use tokio::sync::{OnceCell, RwLock, SetOnce};

/// asstd takes the changes sent to it in order (#90), but one made here can be
/// several calls, the next depending on the last one's answer. A change to a
/// task waits here for the answers to those before it. Completes and deletes,
/// each of its own task, wait for the others but not for one another.
static TURN: LazyLock<Arc<RwLock<()>>> = LazyLock::new(Arc::default);

/// Lists being made for a task, each held until the task is in it. Beside the
/// line, since asstd asks the server for the list, which can take half a
/// minute.
static MAKING: LazyLock<Arc<RwLock<()>>> = LazyLock::new(Arc::default);

/// Set once quitting has waited long enough. A change whose turn comes after
/// that is sent and not waited for.
static LEAVING: SetOnce<()> = SetOnce::const_new();

/// Whether a read may start asstd. The window's first does, and Try Again's;
/// after that the window follows asstd, and systemd starts it.
static READS_START: AtomicBool = AtomicBool::new(true);

static PROXY: OnceCell<AsstProxy<'static>> = OnceCell::const_new();

pub use asst_core::api::describe;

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

fn json<T: DeserializeOwned>(r: zbus::Result<String>) -> Result<T> {
    read(&r.map_err(|e| describe(&e))?)
}

pub fn reads_start(start: bool) {
    READS_START.store(start, Ordering::Relaxed);
}

/// Read something the window shows.
async fn look<B, T>(method: &'static str, body: B) -> Result<T>
where
    B: serde::Serialize + zbus::DynamicType,
    T: DeserializeOwned,
{
    let start = READS_START.load(Ordering::Relaxed);
    json(api::ask(&proxy().await?, method, &body, start).await)
}

fn read<T: DeserializeOwned>(raw: &str) -> Result<T> {
    serde_json::from_str(raw).map_err(|e| format!("unexpected answer from asstd: {e}"))
}

/// A place in the line for `turn`, taken when this is called and not when the
/// future is first polled: relm4's runtime can start a command before one it
/// was given earlier.
fn in_line<G: Send + 'static>(
    turn: impl Future<Output = G> + Send + 'static,
) -> impl Future<Output = G> + Send {
    let mut turn = Box::pin(maybe_done(turn));
    let _ = turn.as_mut().now_or_never();
    async move {
        turn.as_mut().await;
        turn.as_mut().take_output().expect("taken only here")
    }
}

/// A turn with no other change under way.
fn alone() -> impl Future<Output = impl Send> + Send {
    in_line(TURN.clone().write_owned())
}

/// A turn next to the other completes and deletes.
fn beside() -> impl Future<Output = impl Send> + Send {
    in_line(TURN.clone().read_owned())
}

/// The error of a change asstd had not answered when asst quit. It may have
/// been made all the same.
pub const LEFT: &str = "asst quit before asstd answered";

/// Send a change whose turn it is. Its answer, unless quitting stops waiting
/// for it.
async fn send<B, T>(method: &'static str, body: B) -> Result<T>
where
    B: serde::Serialize + zbus::DynamicType,
    T: for<'d> zbus::wire::DynamicDeserialize<'d>,
{
    let left = || Err(LEFT.to_string());
    let proxy = proxy().await?;
    if LEAVING.initialized() {
        let sent = proxy.inner().call_noreply(method, &body).await;
        return sent.map_err(|e| describe(&e)).and_then(|()| left());
    }
    tokio::select! {
        biased;
        answer = proxy.inner().call(method, &body) => answer.map_err(|e| describe(&e)),
        _ = LEAVING.wait() => left(),
    }
}

/// Send a change with no other under way. Its answer, read as JSON.
fn change<B, T>(method: &'static str, body: B) -> impl Future<Output = Result<T>> + Send
where
    B: serde::Serialize + zbus::DynamicType + Send + Sync + 'static,
    T: DeserializeOwned + Send,
{
    let turn = alone();
    async move {
        let _turn = turn.await;
        read(&send::<_, String>(method, body).await?)
    }
}

/// Wait for no more answers: what is still in line is sent as it is.
pub fn leave() {
    let _ = LEAVING.set(());
}

pub async fn status() -> Result<StatusView> {
    look("Status", ()).await
}

pub async fn lists() -> Result<Vec<ListView>> {
    look("Lists", ()).await
}

pub async fn links() -> Result<Vec<LinkView>> {
    look("Links", ()).await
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
    look("Tasks", serde_json::to_string(q).expect("query serializes")).await
}

pub async fn blocks(range: BlockRange) -> Result<Vec<BlockView>> {
    let range = serde_json::to_string(&range).expect("range serializes");
    look("Blocks", range).await
}

pub async fn events(day: chrono::NaiveDate) -> Result<Vec<EventView>> {
    look("Events", day.to_string()).await
}

pub async fn track_ingest(date: &str) -> Result<TrackIngested> {
    look("TrackIngest", date).await
}

pub fn add(spec: &AddSpec) -> impl Future<Output = Result<Added>> + Send + use<> {
    let raw = serde_json::to_string(spec).expect("spec serializes");
    change("Add", raw)
}

fn raw(change: &Change) -> String {
    serde_json::to_string(change).expect("change serializes")
}

pub fn edit(id: &str, edit: &Change) -> impl Future<Output = Result<TaskView>> + Send + use<> {
    change("Edit", (id.to_string(), raw(edit)))
}

/// `edit` of the task at `href` or, where a move has taken it from there, of
/// the one with this UID. The UID alone could name a copy in another list.
pub fn edit_moved(
    href: &str,
    uid: &str,
    edit: &Change,
) -> impl Future<Output = Result<TaskView>> + Send + use<> {
    let turn = alone();
    let (href, uid, raw) = (href.to_string(), uid.to_string(), raw(edit));
    async move {
        let _turn = turn.await;
        let refused = match send::<_, String>("Edit", (href.clone(), raw.clone())).await {
            Ok(answer) => return read(&answer),
            Err(e) => e,
        };
        let moved = tokio::select! {
            moved = is_gone(&href) => moved?,
            _ = LEAVING.wait() => false,
        };
        if !moved {
            return Err(refused);
        }
        read(&send::<_, String>("Edit", (uid, raw)).await?)
    }
}

/// Whether asstd says it has no task at `href`. An asstd that ended over the
/// edit says nothing, and is not started to be asked.
async fn is_gone(href: &str) -> Result<bool> {
    let task = api::ask(&proxy().await?, "Get", &href, false).await;
    Ok(matches!(task, Err(zbus::Error::FDO(e)) if matches!(*e, zbus::fdo::Error::Failed(_))))
}

/// Several edits, up to the first that is refused.
pub fn edit_all(edits: Vec<(String, Change)>) -> impl Future<Output = Result<()>> + Send {
    let turn = alone();
    async move {
        let _turn = turn.await;
        for (id, edit) in edits {
            answered(send::<_, String>("Edit", (id, raw(&edit))).await)?;
        }
        Ok(())
    }
}

/// One change of several: whether to go on with the next. While quitting the
/// rest go out too.
fn answered(answer: Result<String>) -> Result<()> {
    match answer {
        Err(e) if !LEAVING.initialized() => Err(e),
        _ => Ok(()),
    }
}

pub fn complete(id: &str) -> impl Future<Output = Result<TaskView>> + Send + use<> {
    let (turn, id) = (beside(), id.to_string());
    async move {
        let _turn = turn.await;
        read(&send::<_, String>("Complete", id).await?)
    }
}

/// Several completes, up to the first that is refused.
pub fn complete_all(ids: Vec<String>) -> impl Future<Output = Result<()>> + Send {
    let turn = beside();
    async move {
        let _turn = turn.await;
        for id in ids {
            answered(send::<_, String>("Complete", id).await)?;
        }
        Ok(())
    }
}

pub fn reopen(id: &str) -> impl Future<Output = Result<TaskView>> + Send + use<> {
    change("Reopen", id.to_string())
}

/// Ring the task's reminder again at `at`.
pub async fn snooze(id: &str, at: chrono::DateTime<chrono::Utc>) -> Result<()> {
    proxy()
        .await?
        .snooze(id, &at.to_rfc3339())
        .await
        .map_err(|e| describe(&e))
}

pub fn delete(id: &str) -> impl Future<Output = Result<()>> + Send + use<> {
    let (turn, id) = (beside(), id.to_string());
    async move {
        let _turn = turn.await;
        send("Delete", id).await
    }
}

/// The changes sent before this are all answered, and the tasks that lists were
/// being made for are in them.
pub fn settled() -> impl Future<Output = ()> + Send {
    let (turn, made) = (alone(), in_line(MAKING.clone().write_owned()));
    async move {
        // Given up at once: the moves into those lists need turns too.
        drop(turn.await);
        made.await;
    }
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

/// The task with this UID, or `None` when asstd says that it has none.
pub async fn known(uid: &str) -> Result<Option<TaskView>> {
    match look::<_, TaskView>("Get", uid).await {
        Ok(task) => Ok((task.task.uid == uid).then_some(task)),
        Err(e) if e == StoreError::NotFound(uid.into()).to_string() => Ok(None),
        Err(e) => Err(e),
    }
}

/// Give a task back the title or notes that a row of asstd's log keeps.
pub fn restore_notes(row: i64) -> impl Future<Output = Result<RestoredNotes>> + Send + use<> {
    change("RestoreNotes", row)
}

pub fn duplicate(id: &str) -> impl Future<Output = Result<TaskView>> + Send + use<> {
    change("Duplicate", id.to_string())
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

/// Make a list and move the task at `href` into it. Only the move takes a turn;
/// `settled` waits for both. The list, and how the move went.
pub fn create_list_for(
    spec: &ListSpec,
    href: &str,
) -> impl Future<Output = Result<(ListView, Result<TaskView>)>> + Send + use<> {
    let making = in_line(MAKING.clone().read_owned());
    let spec = serde_json::to_string(spec).expect("spec serializes");
    let href = href.to_string();
    async move {
        let _making = making.await;
        let list: ListView = read(&send::<_, String>("CreateList", spec).await?)?;
        let into = raw(&Change {
            list: Some(list.href.clone()),
            ..Change::default()
        });
        let _turn = alone().await;
        let moved = send::<_, String>("Edit", (href, into)).await;
        Ok((list, moved.and_then(|t| read(&t))))
    }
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
pub fn delete_completed(list: Option<&str>) -> impl Future<Output = Result<u32>> + Send + use<> {
    let (turn, list) = (alone(), list.unwrap_or("").to_string());
    async move {
        let _turn = turn.await;
        send("DeleteCompleted", list).await
    }
}

/// A task's iCalendar object, as asst would send it.
pub async fn ics(id: &str) -> Result<String> {
    proxy().await?.ics(id).await.map_err(|e| describe(&e))
}

pub fn delete_list(href: &str) -> impl Future<Output = Result<()>> + Send + use<> {
    // A task on its way out of the list is not to go with it. The delete
    // itself asks the server, which is too long to hold the others back.
    let (settled, href) = (settled(), href.to_string());
    async move {
        settled.await;
        let deleted = proxy().await?.delete_list(&href).await;
        deleted.map_err(|e| describe(&e))
    }
}

pub async fn settings() -> Result<Settings> {
    look("Settings", ()).await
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

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[test]
    fn changes_take_their_turns_in_the_order_they_were_made() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let made: Vec<_> = (0..5000)
            .map(|n| {
                let (turn, order) = (alone(), order.clone());
                relm4::spawn(async move {
                    let _turn = turn.await;
                    order.lock().unwrap().push(n);
                })
            })
            .collect();
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            for change in made {
                change.await.unwrap();
            }
        });
        let order = order.lock().unwrap();
        let late = order.windows(2).filter(|w| w[0] > w[1]).count();
        assert_eq!(late, 0, "of {} changes", order.len());
    }
}

//! Location alarms: asstd follows GeoClue and rings a reminder on arrival,
//! the way the phone does for an iPhone-made one. Each alarm rings once per
//! arrival: it re-arms when the position leaves its radius. GeoClue missing
//! (or refusing us) is logged on every attempt and retried on the next wake.
//! With no location alarm on any open task asstd does not talk to GeoClue at
//! all.
//! A GeoClue that cannot be reached, or reports no position for two
//! minutes, is no silent failure (#12): the status carries why (the window
//! and `asst status` show it), and one notification names the reminders
//! that cannot ring here, once for each reminder, ever.
//!
//! # IP or timezone fallback: not done on purpose. An alarm's radius is
//! about 100 m; an IP guess is off by kilometres, so it would ring at the
//! wrong place or never, which is worse than staying quiet.
//!
//! # ponytail: the arrived-set is memory only, so a restart while inside a
//! radius rings that reminder once more; move it into the `fired` table if
//! that ever annoys anyone.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use asst_core::task::LocationAlarm;
use futures_util::StreamExt;
use zbus::{OwnedObjectPath, Variant};

use crate::daemon::Daemon;

#[zbus::proxy(
    interface = "org.freedesktop.GeoClue2.Manager",
    default_service = "org.freedesktop.GeoClue2",
    default_path = "/org/freedesktop/GeoClue2/Manager"
)]
trait Manager {
    fn get_client(&self) -> zbus::Result<OwnedObjectPath>;
    #[zbus(property)]
    fn available_accuracy_level(&self) -> zbus::Result<u32>;
    #[zbus(property)]
    fn in_use(&self) -> zbus::Result<bool>;
}

#[zbus::proxy(
    interface = "org.freedesktop.GeoClue2.Client",
    default_service = "org.freedesktop.GeoClue2"
)]
trait Client {
    #[zbus(property)]
    fn set_desktop_id(&self, id: String) -> zbus::Result<()>;
    #[zbus(property)]
    fn set_requested_accuracy_level(&self, level: u32) -> zbus::Result<()>;
    fn start(&self) -> zbus::Result<()>;
    #[zbus(signal)]
    fn location_updated(&self, old: OwnedObjectPath, new: OwnedObjectPath) -> zbus::Result<()>;
}

#[zbus::proxy(
    interface = "org.freedesktop.GeoClue2.Location",
    default_service = "org.freedesktop.GeoClue2"
)]
trait Location {
    #[zbus(property)]
    fn latitude(&self) -> zbus::Result<f64>;
    #[zbus(property)]
    fn longitude(&self) -> zbus::Result<f64>;
    #[zbus(property)]
    fn accuracy(&self) -> zbus::Result<f64>;
}

#[zbus::proxy(
    interface = "org.freedesktop.Notifications",
    default_service = "org.freedesktop.Notifications",
    default_path = "/org/freedesktop/Notifications"
)]
trait Notifications {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        actions: &[&str],
        hints: HashMap<&str, Variant<'_>>,
        expire_timeout: i32,
    ) -> zbus::Result<u32>;
    #[zbus(signal)]
    fn action_invoked(&self, id: u32, action_key: &str) -> zbus::Result<()>;
}

/// (href, alarm key) pairs whose radius the position is in now.
type Inside = Arc<Mutex<HashSet<(String, String)>>>;

pub async fn run(daemon: Arc<Daemon>, conn: zbus::Connection) {
    let inside: Inside = Arc::default();
    loop {
        // With no alarm to watch for, leave GeoClue alone: it would be
        // started every round just to say nothing.
        if has_alarms(&daemon) {
            if let Err(e) = one_round(&daemon, &conn, &inside).await {
                // Every failed round, not just the first: on a machine with
                // no position source this is the record that reminders were
                // waiting and could not ring (#12).
                let waiting = alarmed(&daemon).len();
                let noun = if waiting == 1 {
                    "reminder"
                } else {
                    "reminders"
                };
                log::info!(
                    "location reminders wait for GeoClue: {e} ({waiting} \
                     place {noun} waiting)"
                );
            }
        } else {
            daemon.set_location_problem(None);
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(10 * 60)) => {}
            _ = daemon.places_woken() => {}
        }
    }
}

fn has_alarms(daemon: &Daemon) -> bool {
    daemon
        .store()
        .with_location_alarms()
        .map(|r| !r.is_empty())
        .unwrap_or(false)
}

/// GeoClue's EXACT level. GeoClue starts only the sources at or below the
/// level a client asks for, and below STREET it blurs wifi fixes on
/// purpose, so anything less never gives a fix a 100 m radius can use
/// (#43). Each fix is still checked against each radius: see
/// [`fine_enough`].
const REQUESTED_ACCURACY: u32 = 8;

/// How long a started client may stay silent before we say so.
const NO_FIX_AFTER: Duration = Duration::from_secs(120);

/// What the status says when GeoClue is there but never answers.
const NO_POSITION: &str = "This computer has no way to tell where it is (GeoClue \
    reports no position: no GPS, and no working wifi source), so location \
    reminders can't ring here.";

/// What the status says when every fix is coarser than every reminder's
/// radius, as one from the IP address is.
fn too_coarse(accuracy: f64) -> String {
    let within = if accuracy >= 1000.0 {
        format!("{:.0} km", accuracy / 1000.0)
    } else {
        format!("{accuracy:.0} m")
    };
    format!(
        "This computer knows where it is only to within {within}, too coarse \
         for its location reminders; they ring once it has a finer position."
    )
}

/// What the status says when GeoClue cannot be talked to at all.
fn geoclue_down(error: &str) -> String {
    format!(
        "GeoClue is not working on this computer ({error}), so location reminders can't ring here."
    )
}

/// A location reminder, for saying which cannot ring.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Alarmed {
    /// Task href and alarm, to know it again.
    key: String,
    task: String,
    place: String,
}

fn alarmed(daemon: &Daemon) -> Vec<Alarmed> {
    let mut out = Vec::new();
    for row in daemon.store().with_location_alarms().unwrap_or_default() {
        for a in &row.task.location_alarms {
            out.push(Alarmed {
                key: format!("{}#{}", row.href, alarm_key(a)),
                task: row.task.summary.clone(),
                place: a.title.clone(),
            });
        }
    }
    out
}

/// Location reminders cannot ring here, for `why`: say so in the status,
/// and in one notification for the reminders not yet told about.
async fn unavailable(daemon: &Daemon, session: &zbus::Connection, why: String) {
    daemon.set_location_problem(Some(why.clone()));
    let all = alarmed(daemon);
    let path = told_path();
    let told = read_told(&path);
    let fresh = untold(&all, &told);
    if fresh.is_empty() {
        return;
    }
    let (summary, body) = notice(&fresh, &why);
    match tell(session, &summary, &body).await {
        // What is known now is all that was told; a reminder taken away
        // and made again is told about again.
        Ok(()) => write_told(&path, &all),
        Err(e) => log::warn!("telling that location reminders cannot ring: {e}"),
    }
}

/// The reminders in `all` nobody has been told about.
fn untold<'a>(all: &'a [Alarmed], told: &HashSet<String>) -> Vec<&'a Alarmed> {
    all.iter().filter(|a| !told.contains(&a.key)).collect()
}

/// The notification: the reason, and which reminders (the first, and how
/// many more) the phone will ring instead.
fn notice(fresh: &[&Alarmed], why: &str) -> (String, String) {
    let first = fresh.first().expect("something to tell");
    let more = match fresh.len() - 1 {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    (
        "Location reminders can't ring on this computer".to_string(),
        format!(
            "{why}\n“{}” (at {}){more}: your phone still rings them.",
            first.task, first.place
        ),
    )
}

fn told_path() -> std::path::PathBuf {
    asst_core::config::state_dir().join("location-told")
}

fn read_told(path: &std::path::Path) -> HashSet<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn write_told(path: &std::path::Path, all: &[Alarmed]) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let text: String = all.iter().map(|a| format!("{}\n", a.key)).collect();
    if let Err(e) = std::fs::write(path, text) {
        log::warn!("remembering which location reminders were told about: {e}");
    }
}

/// One notification with no buttons, from asst.
pub async fn tell(session: &zbus::Connection, summary: &str, body: &str) -> zbus::Result<()> {
    let proxy = NotificationsProxy::new(session).await?;
    let mut hints = HashMap::new();
    hints.insert("desktop-entry", Variant::from(asst_core::config::APP_ID));
    proxy
        .notify(
            "asst",
            0,
            asst_core::config::APP_ID,
            summary,
            body,
            &[],
            hints,
            -1,
        )
        .await
        .map(|_| ())
}

/// Subscribe and follow the position until woken; an error means GeoClue is
/// not there (or says no). Returns when the subscription ends.
async fn one_round(
    daemon: &Arc<Daemon>,
    session: &zbus::Connection,
    inside: &Inside,
) -> Result<(), String> {
    // GeoClue sits on the system bus; the session one carries notifications.
    let setup = async {
        let conn = zbus::Connection::system()
            .await
            .map_err(|e| format!("system bus: {e}"))?;
        let manager = ManagerProxy::new(&conn)
            .await
            .map_err(|e| format!("manager proxy: {e}"))?;
        let path = manager
            .get_client()
            .await
            .map_err(|e| format!("GetClient: {e}"))?;
        let client = ClientProxy::builder(&conn)
            .path(path)
            .build()
            .await
            .map_err(|e| e.to_string())?;
        client
            .set_desktop_id("asst".into())
            .await
            .map_err(|e| e.to_string())?;
        client
            .set_requested_accuracy_level(REQUESTED_ACCURACY)
            .await
            .map_err(|e| e.to_string())?;
        // No distance threshold: GeoClue drops a fix that lands within it
        // of the last one whatever its accuracy, so a finer fix close by
        // would never come (#43).
        let updates = client
            .receive_location_updated()
            .await
            .map_err(|e| e.to_string())?;
        client.start().await.map_err(|e| format!("Start: {e}"))?;
        Ok::<_, String>((conn, updates))
    };
    let (conn, mut updates) = match setup.await {
        Ok(started) => started,
        Err(e) => {
            // The step label (`Start: `) is for the journal only; the
            // sentence people read keeps the bare error.
            let bare = match e.split_once(": ") {
                Some((label, rest)) if !label.contains('.') => rest,
                _ => e.as_str(),
            };
            let said = bare.replace("org.freedesktop.DBus.Error.", "");
            log::info!("geoclue: setup failed ({e}); {}", geoclue_state().await);
            unavailable(daemon, session, geoclue_down(&said)).await;
            return Err(e);
        }
    };
    log::info!("geoclue: client started; {}", geoclue_state().await);
    let mut fixed = false;
    // Whether the latest fix is one some reminder's radius can use. GeoClue
    // often sends the coarse fix from the IP address first and a finer one
    // seconds later, so coarse fixes are judged only when NO_FIX_AFTER
    // passes with no fine one (#43): from the round's start, and again
    // from each coarse fix that follows a fine one (#47). A fine fix stays
    // good until the next comes, which a machine that does not move may
    // not send for hours.
    let mut usable = false;
    let mut finest_coarse: Option<f64> = None;
    let mut reported = false;
    let silence = tokio::time::sleep(NO_FIX_AFTER);
    tokio::pin!(silence);
    loop {
        let fix;
        tokio::select! {
            () = &mut silence, if !usable && !reported => {
                reported = true;
                let why = match finest_coarse {
                    Some(accuracy) => {
                        log::warn!(
                            "GeoClue has given no fix finer than ±{accuracy:.0} m in \
                             {}s, coarser than every place reminder's radius; \
                             location reminders cannot ring until it has one",
                            NO_FIX_AFTER.as_secs()
                        );
                        too_coarse(accuracy)
                    }
                    None => {
                        log::warn!(
                            "GeoClue has reported no position in {}s (no GPS, and no \
                             working wifi/IP source?); location reminders cannot ring \
                             until it has one",
                            NO_FIX_AFTER.as_secs()
                        );
                        NO_POSITION.to_string()
                    }
                };
                let heard = if finest_coarse.is_some() { "only coarse fixes" } else { "silent" };
                log::info!("geoclue: {heard}; {}", geoclue_state().await);
                unavailable(daemon, session, why).await;
                continue;
            }
            signal = updates.next() => {
                let Some(args) = signal else { return Err("geoclue went away".into()) };
                let args = match args.args() {
                    Ok(a) => a,
                    Err(e) => {
                        log::warn!("reading a position update: {e}");
                        continue;
                    }
                };
                let at = match position_of(&conn, &args.new).await {
                    Ok(at) => at,
                    Err(e) => {
                        log::warn!("reading a position: {e}");
                        continue;
                    }
                };
                if !fixed {
                    // First fix of the round only; coordinates to ~100 m.
                    log::info!(
                        "geoclue: first fix {:.3},{:.3} ±{:.0} m",
                        at.lat,
                        at.lon,
                        at.accuracy
                    );
                }
                fixed = true;
                fix = at;
            }
            _ = daemon.places_woken() => {
                // Keep the subscription unless the last location alarm went.
                if !has_alarms(daemon) {
                    return Ok(());
                }
                continue;
            }
        }
        match check(daemon, session, inside, &fix) {
            Some(true) => {
                usable = true;
                reported = false;
                finest_coarse = None;
                daemon.set_location_problem(None);
            }
            Some(false) => {
                if usable {
                    usable = false;
                    silence
                        .as_mut()
                        .reset(tokio::time::Instant::now() + NO_FIX_AFTER);
                } else if reported && finest_coarse.is_none() {
                    // The status says there is no position at all: say
                    // how coarse this one is now, not two minutes on.
                    reported = false;
                    silence.as_mut().reset(tokio::time::Instant::now());
                }
                finest_coarse = Some(finest_coarse.map_or(fix.accuracy, |a| a.min(fix.accuracy)));
            }
            None => {}
        }
    }
}

/// One line of what GeoClue's manager says about itself, for the journal
/// when a round fails or stays silent (#12). Best effort: it may be the
/// very thing that is down. Accuracy level 0 means no source at all.
async fn geoclue_state() -> String {
    let probe = async {
        let conn = zbus::Connection::system()
            .await
            .map_err(|e| e.to_string())?;
        let m = ManagerProxy::new(&conn).await.map_err(|e| e.to_string())?;
        let level = m
            .available_accuracy_level()
            .await
            .map_err(|e| e.to_string())?;
        let in_use = m.in_use().await.map_err(|e| e.to_string())?;
        Ok::<_, String>(format!("AvailableAccuracyLevel={level} InUse={in_use}"))
    };
    match tokio::time::timeout(Duration::from_secs(5), probe).await {
        Ok(Ok(line)) => line,
        Ok(Err(e)) => format!("manager unreadable: {e}"),
        Err(_) => "manager unreadable: timed out".into(),
    }
}

/// A position from GeoClue, and how far from it the truth may be.
struct Fix {
    lat: f64,
    lon: f64,
    /// Metres.
    accuracy: f64,
}

/// The coordinates of a GeoClue location object.
async fn position_of(conn: &zbus::Connection, path: &OwnedObjectPath) -> Result<Fix, String> {
    let location = LocationProxy::builder(conn)
        .path(path.clone())
        .build()
        .await
        .map_err(|e| e.to_string())?;
    let lat = location.latitude().await.map_err(|e| e.to_string())?;
    let lon = location.longitude().await.map_err(|e| e.to_string())?;
    let accuracy = location.accuracy().await.map_err(|e| e.to_string())?;
    Ok(Fix { lat, lon, accuracy })
}

/// Ring every open task's alarm whose radius now holds the position, once
/// per arrival. An alarm whose radius is finer than the fix is left as it
/// was, neither rung nor cleared. Whether any alarm could use the fix, or
/// None when the alarms could not be read, which says nothing of the fix.
fn check(daemon: &Daemon, conn: &zbus::Connection, inside: &Inside, fix: &Fix) -> Option<bool> {
    let rows = match daemon.store().with_location_alarms() {
        Ok(rows) => rows,
        Err(e) => {
            log::warn!("reading the location reminders: {e}");
            return None;
        }
    };
    let mut guard = inside.lock().unwrap_or_else(|p| p.into_inner());
    let mut used = false;
    for row in rows {
        for a in &row.task.location_alarms {
            used |= fine_enough(fix.accuracy, a.radius);
            let key = (row.href.clone(), alarm_key(a));
            match reading(
                metres(fix.lat, fix.lon, a.lat, a.lon),
                fix.accuracy,
                a.radius,
            ) {
                Reading::Outside => {
                    guard.remove(&key);
                    continue;
                }
                Reading::Unsure => continue,
                Reading::Inside if !guard.insert(key) => continue, // already inside: seen
                Reading::Inside => {}
            }
            let (conn, href, title) = (conn.clone(), row.href.clone(), a.title.clone());
            let summary = row.task.summary.clone();
            tokio::spawn(async move {
                if let Err(e) = arrived(&conn, &summary, &title, &href).await {
                    log::warn!("showing a location reminder: {e}");
                }
            });
        }
    }
    Some(used)
}

/// What a fix says about one alarm.
#[derive(Debug, PartialEq, Eq)]
enum Reading {
    Inside,
    Outside,
    Unsure,
}

/// What a fix `accuracy` metres wide, `distance` metres from an alarm's
/// centre, says about a radius of `radius` metres: inside only when the fix
/// is as fine as the radius, outside only when even its near edge is beyond
/// it, so a fix wandering over the edge neither rings again nor re-arms.
fn reading(distance: f64, accuracy: f64, radius: u32) -> Reading {
    let radius_m = f64::from(radius);
    if distance > radius_m + accuracy {
        Reading::Outside
    } else if fine_enough(accuracy, radius) && distance <= radius_m {
        Reading::Inside
    } else {
        Reading::Unsure
    }
}

/// Whether a fix that may be `accuracy` metres off can tell if it is
/// inside a radius of `radius` metres.
fn fine_enough(accuracy: f64, radius: u32) -> bool {
    accuracy <= f64::from(radius)
}

fn alarm_key(a: &LocationAlarm) -> String {
    if a.uid.is_empty() {
        format!("{},{},{}", a.lat, a.lon, a.radius)
    } else {
        a.uid.clone()
    }
}

async fn arrived(
    conn: &zbus::Connection,
    summary: &str,
    title: &str,
    href: &str,
) -> zbus::Result<()> {
    let proxy = NotificationsProxy::new(conn).await?;
    let mut hints = HashMap::new();
    hints.insert("desktop-entry", Variant::from(asst_core::config::APP_ID));
    let id = proxy
        .notify(
            "asst",
            0,
            asst_core::config::APP_ID,
            summary,
            &format!("Arrived at {title}"),
            &["default", "Open"],
            hints,
            -1,
        )
        .await?;
    let mut actions = proxy.receive_action_invoked().await?;
    while let Some(signal) = actions.next().await {
        if let Ok(args) = signal.args()
            && args.id == id
            && args.action_key == "default"
        {
            let _ = asst_core::api::open_in_window(conn, href, None).await;
            break;
        }
    }
    Ok(())
}

/// Metres between two points, on a sphere close enough.
fn metres(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let r = 6_371_000.0;
    let (lat1, lat2) = (lat1.to_radians(), lat2.to_radians());
    let dlat = lat2 - lat1;
    let dlon = (lon2 - lon1).to_radians();
    let a = (dlat / 2.0).sin().powi(2) + lat1.cos() * lat2.cos() * (dlon / 2.0).sin().powi(2);
    2.0 * r * a.sqrt().asin()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_fix_finer_than_the_radius_counts() {
        assert!(fine_enough(30.0, 100));
        assert!(fine_enough(100.0, 100));
        // GeoClue's IP source, at city level.
        assert!(!fine_enough(25_000.0, 100));
        assert!(!fine_enough(f64::NAN, 100));
    }

    #[test]
    fn only_a_fix_clearly_outside_re_arms_and_only_a_fine_one_rings() {
        assert_eq!(reading(40.0, 20.0, 100), Reading::Inside);
        // Over the edge by less than the fix's width: could be either.
        assert_eq!(reading(105.0, 20.0, 100), Reading::Unsure);
        assert_eq!(reading(130.0, 20.0, 100), Reading::Outside);
        // A fix from the IP address: unsure near, outside far away.
        assert_eq!(reading(0.0, 25_000.0, 100), Reading::Unsure);
        assert_eq!(reading(100_000.0, 25_000.0, 100), Reading::Outside);
        assert_eq!(reading(0.0, f64::NAN, 100), Reading::Unsure);
    }

    #[test]
    fn a_radius_of_100_m_holds_the_same_point() {
        assert!(metres(40.7, -74.0, 40.7, -74.0) < f64::EPSILON);
        // A tenth of a degree of latitude is 11.1 km.
        assert!(metres(40.7, -74.0, 40.8, -74.0) > 11_000.0);
    }

    fn alarm(href: &str, task: &str, place: &str) -> Alarmed {
        Alarmed {
            key: format!("{href}#{place}"),
            task: task.into(),
            place: place.into(),
        }
    }

    #[test]
    fn each_reminder_is_told_about_once_and_again_if_made_anew() {
        let dir = std::env::temp_dir().join(format!("asst-told-{}", std::process::id()));
        let path = dir.join("location-told");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(read_told(&path).is_empty(), "no file, nothing told");

        let gym = alarm("/l/a.ics", "Gym", "The gym");
        let shop = alarm("/l/b.ics", "Milk", "The shop");
        let all = vec![gym.clone(), shop.clone()];
        assert_eq!(untold(&all, &read_told(&path)), [&gym, &shop]);

        write_told(&path, &all);
        assert!(untold(&all, &read_told(&path)).is_empty());
        // One more reminder: only it is news.
        let bank = alarm("/l/c.ics", "Cash", "The bank");
        let more = vec![gym.clone(), shop, bank.clone()];
        assert_eq!(untold(&more, &read_told(&path)), [&bank]);
        // The gym one is taken away, and written again later: told again.
        write_told(&path, std::slice::from_ref(&bank));
        assert_eq!(untold(&all, &read_told(&path)), [&gym, &all[1]]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_notice_names_the_reason_and_the_reminders() {
        let one = alarm("/l/a.ics", "Gym", "The gym");
        let two = alarm("/l/b.ics", "Milk", "The shop");
        let (summary, body) = notice(&[&one], NO_POSITION);
        assert_eq!(summary, "Location reminders can't ring on this computer");
        assert!(body.starts_with(NO_POSITION));
        assert!(body.ends_with("“Gym” (at The gym): your phone still rings them."));
        let (_, body) = notice(
            &[&one, &two, &two],
            &geoclue_down("NoReply: Remote peer disconnected"),
        );
        assert!(body.starts_with(
            "GeoClue is not working on this computer (NoReply: Remote peer disconnected), so \
             location reminders can't ring here."
        ));
        assert!(body.contains("“Gym” (at The gym) and 2 more:"));
    }
}

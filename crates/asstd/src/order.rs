//! Changes in the order they were sent (#90).

use std::collections::HashMap;
use std::fmt::Write;
use std::sync::Arc;

use zbus::message::Header;
use zbus::names::{InterfaceName, MemberName};
use zbus::object_server::{DispatchResult, Interface, SignalEmitter};
use zbus::zvariant::{OwnedVariant, Variant};
use zbus::{BoxDBusError, Connection, Message, ObjectServer, fdo};

use crate::service::Service;

/// The calls that change something kept here. None of them waits for a server
/// or for another program, so none holds up the calls behind it.
const CHANGES: [&str; 13] = [
    "Add",
    "Edit",
    "Complete",
    "Reopen",
    "Snooze",
    "Delete",
    "Duplicate",
    "DeleteCompleted",
    "Link",
    "Unlink",
    "Publish",
    "RestoreNotes",
    "SetSettings",
];

/// `Service` on the bus. zbus can give every call a task of its own, and then
/// of two texts sent one after the other the older can be saved last, or it
/// can finish each call before it takes the next, and then one that waits for
/// the server holds up all others. Here a change is finished before the next
/// call is taken, and any other call gets a task.
pub struct InOrder(pub Arc<Service>);

#[zbus::export::async_trait::async_trait]
impl Interface for InOrder {
    fn name() -> InterfaceName<'static> {
        Service::name()
    }

    fn spawn_tasks_for_methods(&self) -> bool {
        false
    }

    fn call<'call>(
        &'call self,
        server: &'call ObjectServer,
        connection: &'call Connection,
        msg: &'call Message,
        name: MemberName<'call>,
    ) -> DispatchResult<'call> {
        if CHANGES.contains(&name.as_str()) {
            return self.0.call(server, connection, msg, name);
        }
        let (service, connection, msg) = (self.0.clone(), connection.clone(), msg.clone());
        DispatchResult::Async(Box::pin(async move {
            tokio::spawn(async move {
                let header = msg.header();
                let name = header.member().expect("zbus looked it up").as_ref();
                let unknown = fdo::Error::UnknownMethod(format!("Unknown method '{name}'"));
                let done = match service.call(connection.object_server(), &connection, &msg, name) {
                    DispatchResult::Async(answered) => answered.await,
                    DispatchResult::NotFound | DispatchResult::RequiresMut => Err(unknown.into()),
                };
                if let Err(e) = done
                    && let Err(e) = connection.reply_dbus_error(&header, e).await
                {
                    log::warn!("answering a call: {e}");
                }
            });
            Ok(())
        }))
    }

    /// No method of `Service` needs it to itself.
    fn call_mut<'call>(
        &'call mut self,
        _: &'call ObjectServer,
        _: &'call Connection,
        _: &'call Message,
        _: MemberName<'call>,
    ) -> DispatchResult<'call> {
        DispatchResult::NotFound
    }

    async fn get(
        &self,
        property: &str,
        server: &ObjectServer,
        connection: &Connection,
        header: Option<&Header<'_>>,
        emitter: &SignalEmitter<'_>,
    ) -> Option<Result<OwnedVariant, BoxDBusError>> {
        let service: &Service = &self.0;
        service
            .get(property, server, connection, header, emitter)
            .await
    }

    async fn get_all(
        &self,
        server: &ObjectServer,
        connection: &Connection,
        header: Option<&Header<'_>>,
        emitter: &SignalEmitter<'_>,
    ) -> fdo::Result<HashMap<String, OwnedVariant>> {
        self.0.get_all(server, connection, header, emitter).await
    }

    /// `Service` has no property to set.
    async fn set_mut(
        &mut self,
        _: &str,
        _: &Variant<'_>,
        _: &ObjectServer,
        _: &Connection,
        _: Option<&Header<'_>>,
        _: &SignalEmitter<'_>,
    ) -> Option<Result<(), BoxDBusError>> {
        None
    }

    fn introspect_to_writer(&self, writer: &mut dyn Write, level: usize) {
        self.0.introspect_to_writer(writer, level);
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    use asst_core::api::{AddSpec, AsstProxy, Change, OBJECT_PATH};
    use asst_core::config::Config;
    use asst_core::store::Store;
    use tokio::time::timeout;
    use zbus::connection::Builder;

    use super::*;
    use crate::daemon::Daemon;

    /// A daemon with one list, its end of a connection and a client's.
    async fn connected() -> (Arc<Daemon>, Connection, AsstProxy<'static>) {
        let zone: chrono_tz::Tz = "America/New_York".parse().unwrap();
        let mut store = Store::in_memory(zone).unwrap();
        store
            .apply_lists(&[asst_core::caldav::RemoteList {
                href: "/cal/home/".into(),
                name: "Home".into(),
                color: None,
                order: None,
                sync_token: Some("t1".into()),
                ctag: None,
                writable: true,
            }])
            .unwrap();
        let (daemon, _events) = Daemon::new(Config::default(), store, zone);
        let service = Service {
            daemon: daemon.clone(),
        };
        let (here, there) = UnixStream::pair().unwrap();
        let server = Builder::unix_stream(here)
            .server(zbus::Guid::generate())
            .p2p()
            .serve_at(OBJECT_PATH, InOrder(Arc::new(service)));
        let client = Builder::unix_stream(there).p2p();
        let (server, client) = tokio::try_join!(server.build(), client.build()).unwrap();
        let proxy = AsstProxy::new(&client).await.unwrap();
        (daemon, server, proxy)
    }

    fn titled(title: &str) -> String {
        serde_json::to_string(&Change {
            summary: Some(title.into()),
            ..Change::default()
        })
        .unwrap()
    }

    fn task(daemon: &Daemon) -> String {
        let spec = AddSpec {
            text: "Kilo".into(),
            list: Some("home".into()),
            ..AddSpec::default()
        };
        daemon.add(&spec).unwrap().task.href
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_last_text_sent_is_the_one_saved() {
        let (daemon, _server, proxy) = connected().await;
        let href = task(&daemon);
        let mut wrong = Vec::new();
        for round in 0..40 {
            for n in 0..10 {
                let edit = (href.as_str(), titled(&format!("{round}.{n}")));
                proxy.inner().call_noreply("Edit", &edit).await.unwrap();
            }
            // Answered after them all, whatever their order was.
            tokio::time::sleep(Duration::from_millis(10)).await;
            let saved = daemon.get(&href).unwrap().task.summary;
            if saved != format!("{round}.9") {
                wrong.push(saved);
            }
        }
        assert_eq!(wrong, Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_call_that_waits_for_the_server_holds_up_no_other() {
        let (daemon, _server, proxy) = connected().await;
        let href = task(&daemon);
        // No sync loop runs here, so this is never answered.
        proxy.inner().call_noreply("Sync", &()).await.unwrap();
        let soon = Duration::from_secs(1);
        let edited = timeout(soon, proxy.edit(&href, &titled("Kiloa"))).await;
        edited.expect("a change is answered").unwrap();
        let read = timeout(soon, proxy.get(&href)).await;
        assert!(read.expect("a read is answered").unwrap().contains("Kiloa"));
    }

    #[tokio::test]
    async fn what_cannot_be_done_is_answered() {
        let (_daemon, _server, proxy) = connected().await;
        let said = |r: zbus::Result<String>| r.unwrap_err().to_string();
        assert!(said(proxy.get("nothing").await).contains("nothing"));
        assert!(said(proxy.edit("nothing", &titled("a")).await).contains("nothing"));
        let unknown = proxy.inner().call::<_, _, ()>("Nothing", &()).await;
        let unknown = unknown.unwrap_err().to_string();
        assert!(unknown.contains("Unknown method"), "{unknown}");
    }

    /// A name in `CHANGES` that no method has would leave its method out of
    /// the order without a word.
    #[tokio::test]
    async fn each_change_is_a_method() {
        let (_daemon, server, _proxy) = connected().await;
        let served = server.object_server().interface::<_, InOrder>(OBJECT_PATH);
        let mut xml = String::new();
        let service = served.await.unwrap();
        service.get().await.introspect_to_writer(&mut xml, 0);
        for change in CHANGES {
            let method = format!("<method name=\"{change}\">");
            assert!(xml.contains(&method), "{change} in {xml}");
        }
    }
}

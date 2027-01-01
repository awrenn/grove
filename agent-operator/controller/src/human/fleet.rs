//! Authenticated Grove event stream. A fresh connection always starts with
//! a filtered snapshot. A gap, relist or policy change requires resync.
use super::*;
use crate::{
    resources::HISTORY,
    watch::fleet::{owner, run},
};
use access::Access;
use agent_operator::events::Fact;
use axum::{
    http::StatusCode,
    response::{
        sse::{Event, KeepAlive},
        IntoResponse, Response, Sse,
    },
    routing::get,
    Router,
};
use futures_util::StreamExt;
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use kube::api::ListParams;
use tokio::sync::watch;

use super::policy::Invalidation;
use tokio::sync::broadcast;

pub(super) async fn history(app: &App, access: &Access, cursor: &str) -> Result<Value> {
    let mut params = ListParams::default().labels(HISTORY).limit(50);
    if !cursor.is_empty() {
        params = params.continue_token(cursor);
    }
    let page = app.runs.list(&params).await?;
    let runs = page
        .items
        .iter()
        .filter(|r| access.admin() || app.inventory.visible(access, owner(r)))
        .map(run)
        .collect::<Vec<_>>();
    Ok(json!({"runs":runs,"continue":page.metadata.continue_}))
}
pub(super) async fn serve(
    app: App,
    tls: TlsAcceptor,
    socket: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
) -> Result<()> {
    let stream = tokio::time::timeout(Duration::from_secs(10), tls.accept(socket)).await??;
    let id = fingerprint(
        &stream
            .get_ref()
            .1
            .peer_certificates()
            .context("certificate required")?[0],
    );
    stream_fleet(app, id, stream, None).await
}
pub(super) async fn session(
    app: App,
    mut io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
) -> Result<()> {
    let (id, revision) = tokio::time::timeout(Duration::from_secs(10), async {
        let len = io.read_u16().await? as usize;
        ensure!(len <= 4096, "oversized session");
        let mut data = vec![0; len];
        io.read_exact(&mut data).await?;
        let db = app.db.lock().await;
        let c = db.connection();
        let id = sessions::verify(c, std::str::from_utf8(&data)?)?.credential;
        let revision = revisions::current(c, &principal(c, &id)?)?;
        Ok::<_, anyhow::Error>((id, revision))
    })
    .await??;
    stream_fleet(app, id, io, Some(revision)).await
}
async fn stream_fleet(
    app: App,
    id: String,
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    revision: Option<i64>,
) -> Result<()> {
    let router = Router::new().route("/v1/fleet", get(move || subscribe(app, id, revision)));
    hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(10))
        .keep_alive(false)
        .serve_connection(TokioIo::new(stream), TowerToHyperService::new(router))
        .await?;
    Ok(())
}
struct Viewer {
    app: App,
    human: String,
    access: Access,
    device: String,
    revision: i64,
    sub: crate::watch::fleet::Subscription,
    messages: broadcast::Receiver<Fact>,
    permissions: broadcast::Receiver<Invalidation>,
    accounts: watch::Receiver<[bool; 2]>,
}
impl Viewer {
    async fn next(&mut self) -> Option<Event> {
        loop {
            tokio::select! {
                biased;
                result = self.accounts.changed() => {
                    result.ok()?;
                    if *self.accounts.borrow() != [true; 2] { return None; }
                    let db = self.app.db.lock().await;
                    let c = db.connection();
                    if principal(c, &self.device).ok()? != self.human
                        || !agent_operator::identity::live(true,self.revision,revisions::current(c, &self.human).ok()?) {
                        return None;
                    }
                }
                audience = self.permissions.recv() => {
                    if audience.ok()??.matches(&self.human, &self.access) { return None; }
                }
                change = self.sub.next(&self.app.inventory, &self.access) => {
                    return Event::default().event("fleet.changed").json_data(change?).ok();
                }
                fact = self.messages.recv() => {
                    let Fact::Message { id, source, destination, sent_at } = fact.ok()? else { continue };
                    let visible = |uid: &str| self.access.admin() || uid == self.human
                        || self.app.inventory.visible(&self.access, uid);
                    if visible(&source) && visible(&destination) {
                        return Event::default().event("message.sent").json_data(json!({
                            "id": id, "source": source, "destination": destination, "sentAt": sent_at
                        })).ok();
                    }
                }
            }
        }
    }
}
async fn subscribe(
    app: App,
    device: String,
    admitted: Option<i64>,
) -> Result<Response, StatusCode> {
    let accounts = app.policy.ready.subscribe();
    let permissions = app.policy.changes.subscribe();
    if *accounts.borrow() != [true; 2] {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let access = Access::load(&app, &device)
        .await
        .map_err(|_| StatusCode::FORBIDDEN)?;
    let (human, revision) = {
        let db = app.db.lock().await;
        let c = db.connection();
        let human = principal(c, &device).map_err(|_| StatusCode::FORBIDDEN)?;
        let revision = revisions::current(c, &human).map_err(|_| StatusCode::FORBIDDEN)?;
        if admitted.is_some_and(|prior| prior != revision) {
            return Err(StatusCode::FORBIDDEN);
        }
        (human, revision)
    };
    let messages = app.events.subscribe();
    let (sub, initial) = app
        .inventory
        .subscribe(&access)
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    if !permissions.is_empty() || accounts.has_changed().unwrap_or(true) {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let first = Event::default()
        .event("fleet.snapshot")
        .json_data(initial)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let viewer = Viewer {
        app,
        device,
        human,
        revision,
        sub,
        messages,
        permissions,
        accounts,
        access,
    };
    let stream = futures_util::stream::once(
        async move { Ok::<_, std::convert::Infallible>(first) },
    )
    .chain(futures_util::stream::unfold(viewer, |mut v| async move {
        Some((Ok(v.next().await?), v))
    }));
    Ok(Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::super::tests::{enroll, request};
    use super::*;
    use crate::resources::{AgentRun, AgentRunSpec, AgentSchedule, AgentScheduleSpec, Invocation};
    use kube::{runtime::watcher::Event::*, ResourceExt};
    use std::collections::HashSet;

    #[tokio::test]
    async fn scoped_snapshot_deltas_and_permission_loss() -> Result<()> {
        let (app, k, _) = crate::tests::fixture().await;
        let (alice, device) = enroll(app.db.lock().await.connection(), "alice")?;
        app.policy.binding_event(Some(Applied(serde_json::from_value(json!({"metadata":{"name":"team","resourceVersion":"2"},"spec":{"subjects":[{"user":"alice"}],"role":"user","selector":{"matchLabels":{"team":"dev"}}}}))?)));
        let resolve = json!({"identity":"agent","action":"resolve","name":"shepherd"});
        assert!(request(&app, alice.clone(), resolve.clone()).await?["error"].is_string());
        k.lock().await.get_mut("agents/shepherd").unwrap()["metadata"]["labels"] =
            json!({"team":"dev"});
        assert_eq!(
            request(&app, alice.clone(), resolve).await?["uid"],
            app.root
        );
        let mut a = app.agents.get("shepherd").await?;
        a.spec.definition.instructions = "sensitive".into();
        a.annotations_mut()
            .insert("hidden".into(), "sensitive".into());
        let mut neighbor = a.clone();
        neighbor.metadata.uid = Some("other".into());
        neighbor.metadata.name = Some("other".into());
        neighbor.labels_mut().clear();
        let inv = &app.inventory;
        inv.agents(Restarted(vec![a.clone(), neighbor.clone()]));
        let job = Invocation::named(a.id(), "sensitive".into());
        let mut r = AgentRun::new("r", AgentRunSpec::new(job.clone()));
        r.metadata.uid = Some("r1".into());
        inv.runs(Restarted(vec![r.clone()]));
        let mut s = AgentSchedule::new(
            "s",
            AgentScheduleSpec {
                invocation: job,
                cron: "0 * * * *".into(),
                timezone: "UTC".into(),
                creator: None,
                owner: None,
                suspended: false,
            },
        );
        s.metadata.uid = Some("s1".into());
        inv.schedules(Restarted(vec![s]));
        let access = Access::load(&app, &device).await?;
        for uid in [a.id(), neighbor.id()] {
            let mut archived = AgentRun::new(
                &uid,
                AgentRunSpec::new(Invocation::named(uid.clone(), "sensitive".into())),
            );
            archived.metadata.uid = Some(format!("archive-{uid}"));
            archived
                .labels_mut()
                .insert(crate::resources::ARCHIVED.into(), "true".into());
            k.lock()
                .await
                .insert(format!("agentruns/{uid}"), json!(archived));
        }
        let page = request(
            &app,
            alice,
            json!({"identity":"agent","action":"history","cursor":""}),
        )
        .await?;
        assert_eq!(page["runs"].as_array().unwrap().len(), 1);
        assert_eq!(page["runs"][0]["agent"], a.id());
        assert!(!page.to_string().contains("sensitive"));
        let (mut sub, first) = inv.subscribe(&access).unwrap();
        assert_eq!(first.updated.len(), 3);
        let data = serde_json::to_string(&first)?;
        for field in [
            "sensitive",
            "metadata",
            "instructions",
            "other",
            "resourceVersion",
        ] {
            assert!(!data.contains(field), "{field}");
        }
        neighbor.spec.suspended = true;
        inv.agents(Applied(neighbor));
        r.status = Some(crate::resources::Status {
            phase: "Running".into(),
            activity: Some("Busy".into()),
            ..Default::default()
        });
        inv.runs(Applied(r));
        let next = sub.next(inv, &access).await.unwrap();
        assert_eq!(next.updated.len(), 1);
        assert_eq!(next.updated[0].uid(), "r1");
        assert_eq!(json!(next.updated[0])["activity"], "Busy");
        a.labels_mut().clear();
        inv.agents(Applied(a.clone()));
        let gone = sub.next(inv, &access).await.unwrap();
        assert!(gone.updated.is_empty());
        assert_eq!(
            gone.removed.into_iter().collect::<HashSet<_>>(),
            HashSet::from([a.id(), "s1".into(), "r1".into()])
        );
        a.labels_mut().insert("team".into(), "dev".into());
        inv.agents(Applied(a.clone()));
        assert_eq!(sub.next(inv, &access).await.unwrap().updated.len(), 3);
        a.metadata.uid = Some("replacement".into());
        inv.agents(Applied(a.clone()));
        assert_eq!(sub.next(inv, &access).await.unwrap().removed.len(), 3);
        assert_eq!(
            sub.next(inv, &access).await.unwrap().updated[0].uid(),
            "replacement"
        );
        inv.agents(Restarted(vec![a.clone()]));
        assert!(sub.next(inv, &access).await.is_none());
        let (mut slow, snapshot) = inv.subscribe(&access).unwrap();
        assert_eq!(snapshot.updated.len(), 1);
        for _ in 0..520 {
            inv.agents(Applied(a.clone()));
        }
        assert!(slow.next(inv, &access).await.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn mtls_fleet_stream_filters_messages_and_invalidates_only_affected_users() -> Result<()>
    {
        let (app, _, _) = crate::tests::fixture().await;
        app.policy.binding_event(Some(Applied(serde_json::from_value(json!({"metadata":{"name":"team","resourceVersion":"2"},"spec":{"subjects":[{"user":"alice"}],"role":"user","selector":{"matchLabels":{"team":"dev"}}}}))?)));
        let (alice, _) = enroll(app.db.lock().await.connection(), "alice")?;
        let tls = acceptor(app.db.lock().await.connection())?;
        app.inventory
            .agents(Restarted(vec![app.agents.get("shepherd").await?]));
        app.inventory.runs(Restarted(vec![]));
        app.inventory.schedules(Restarted(vec![]));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?;
        let state = app.clone();
        let task = tokio::spawn(async move { serve(state, tls, listener.accept().await?.0).await });
        let socket = tokio::net::TcpStream::connect(port).await?;
        let mut client = alice
            .connect("mailbox.internal".try_into()?, socket)
            .await?;
        client
            .write_all(b"GET /v1/fleet HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await?;
        let mut data = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), async {
            while !data.ends_with(b"\n\n") {
                data.push(client.read_u8().await?);
            }
            anyhow::Ok(())
        })
        .await??;
        let header = String::from_utf8(data)?;
        assert!(
            header.contains("200 OK")
                && header.contains("fleet.snapshot")
                && header.contains("\"updated\":[]")
        );
        app.events
            .send(Fact::Message {
                id: 1,
                source: "hidden".into(),
                destination: "human:alice".into(),
                sent_at: 1,
            })
            .unwrap();
        let change = |user: &str| {
            Some(Applied(
                serde_json::from_value(
                    json!({"metadata":{"name":"group"},"spec":{"users":[user]}}),
                )
                .unwrap(),
            ))
        };
        app.policy.group_event(change("bob"));
        let mut agent = app.agents.get("shepherd").await?;
        agent.labels_mut().insert("team".into(), "dev".into());
        app.inventory.agents(Applied(agent));
        app.events
            .send(Fact::Message {
                id: 2,
                source: app.root.clone(),
                destination: "human:alice".into(),
                sent_at: 2,
            })
            .unwrap();
        let mut frames = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), async {
            while !frames.ends_with(b"\n\n")
                || !String::from_utf8_lossy(&frames).contains("message.sent")
            {
                frames.push(client.read_u8().await?);
            }
            anyhow::Ok(())
        })
        .await??;
        let frames = String::from_utf8(frames)?;
        assert!(
            frames.contains("fleet.changed")
                && frames.contains("shepherd")
                && !frames.contains("hidden"),
            "{frames}"
        );
        app.policy.group_event(change("alice"));
        tokio::time::timeout(Duration::from_secs(3), task).await???;
        Ok(())
    }
}

#[cfg(test)]
#[tokio::test]
async fn jwt_stream_is_fenced_by_account_revision() -> Result<()> {
    use crate::human::tests::enroll;
    use agent_operator::identity::RootKind;
    let (app, _, _) = crate::tests::fixture().await;
    let (_, id) = enroll(app.db.lock().await.connection(), "reader")?;
    let agent = app.agents.get("shepherd").await?;
    app.inventory
        .agents(kube::runtime::watcher::Event::Restarted(vec![agent]));
    let grant = sessions::issue(app.db.lock().await.connection(), &id, RootKind::Certificate)?;
    let bearer = grant["session"].as_str().unwrap();
    let (server, mut socket) = tokio::io::duplex(16384);
    let task = tokio::spawn(session(app.clone(), server));
    socket.write_u16(bearer.len() as u16).await?;
    socket.write_all(bearer.as_bytes()).await?;
    socket
        .write_all(b"GET /v1/fleet HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await?;
    let mut data = vec![0; 8192];
    let n = tokio::time::timeout(Duration::from_secs(3), socket.read(&mut data)).await??;
    assert!(String::from_utf8_lossy(&data[..n]).contains("200 OK"));
    {
        let db = app.db.lock().await;
        let c = db.connection();
        accounts::audit(c, "admin", "", "disconnect", "human:reader", "human:reader")?;
        assert!(sessions::verify(c, bearer).is_err());
    }
    app.policy.account_changed();
    tokio::time::timeout(Duration::from_secs(3), task).await???;
    Ok(())
}

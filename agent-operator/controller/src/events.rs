//! Administrative event plane. Only mounted on the pod's loopback listener.
use agent_operator::{
    events::{Fact, Filter, Subscription},
    store::Store,
};
use axum::{
    extract::{ConnectInfo, Query, State},
    http::{header, StatusCode},
    response::{
        sse::{Event, KeepAlive},
        IntoResponse, Sse,
    },
    routing::get,
    Router,
};
use futures_util::stream;
use serde::Deserialize;
use serde_json::json;
use std::{convert::Infallible, net::SocketAddr};
use tokio::sync::broadcast;

pub type Bus = broadcast::Sender<Fact>;

pub fn attach(store: &mut Store) -> Bus {
    let bus = Bus::new(256);
    let sender = bus.clone();
    store.on_commit(move |fact| {
        let _ = sender.send(fact);
    });
    bus
}

pub fn router(bus: Bus) -> Router {
    Router::new()
        .route("/v1/events", get(subscribe))
        .with_state(bus)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    types: String,
}

fn filter(types: &str) -> Result<Filter, StatusCode> {
    let mut f = Filter::default();
    for t in types.split(',') {
        match t {
            "message.sent" => f.messages = true,
            "agent.spawned" => f.spawns = true,
            "run.started" => f.starts = true,
            "run.finished" => f.finishes = true,
            _ => return Err(StatusCode::BAD_REQUEST),
        }
    }
    Ok(f)
}

fn encode(f: &Fact) -> Event {
    let (name, data) = match f {
        Fact::Message {
            id,
            source,
            destination,
            sent_at,
        } => (
            "message.sent",
            json!({"id":id,"source":source,"destination":destination,"sentAt":sent_at}),
        ),
        Fact::Spawn { agent, owner } => ("agent.spawned", json!({"agent":agent,"owner":owner})),
        Fact::Start { agent, run } => ("run.started", json!({"agent":agent,"run":run})),
        Fact::Finish {
            agent,
            run,
            outcome,
        } => (
            "run.finished",
            json!({"agent":agent,"run":run,"outcome":format!("{outcome:?}")}),
        ),
    };
    Event::default().event(name).data(data.to_string())
}

async fn subscribe(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    State(bus): State<Bus>,
    Query(query): Query<Selection>,
) -> Result<impl IntoResponse, StatusCode> {
    let sub = Subscription::connect(peer.ip().is_loopback(), filter(&query.types)?)
        .ok_or(StatusCode::FORBIDDEN)?;
    let events = stream::unfold((bus.subscribe(), sub), |(mut rx, sub)| async move {
        // Lag closes this subscriber only. Reconnect starts at the live edge.
        while let Ok(fact) = rx.recv().await {
            if let Some(event) = sub.deliver(&fact) {
                return Some((Ok::<_, Infallible>(encode(event)), (rx, sub)));
            }
        }
        None
    });
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Sse::new(events).keep_alive(KeepAlive::default()),
    ))
}

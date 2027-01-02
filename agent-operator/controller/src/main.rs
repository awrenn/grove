mod api;
#[path = "../../src/appearance.rs"]
mod appearance;
mod artifacts;
mod avatar;
mod backup;
mod companions;
mod database;
mod db;
mod demand;
mod events;
mod feedback;
#[path = "../../src/fleet_view.rs"]
mod fleet_view;
mod hosted;
mod human;
mod identity;
mod leases;
mod locks;
mod memory;
mod queue;
mod reconcile;
mod resources;
mod sizing;
mod revision;
mod runtime;
mod services;
mod snapshot;
mod sts;
mod telemetry;
#[path = "../../src/transport.rs"]
mod transport;
mod watch;
mod workload;
#[cfg(test)]
use agent_operator::store::Store;
use anyhow::{ensure, Result};
use kube::{Api, Client, CustomResourceExt, ResourceExt};
use resources::*;
use std::sync::Arc;
#[cfg(test)]
use tokio::sync::Mutex;

#[derive(Clone)]
struct App {
    backup_claim: Option<String>,
    reconcile_concurrency: usize,
    agent_lookup_timeout: std::num::NonZeroU32,
    sts: Option<Arc<sts::Issuer>>,
    leases: leases::Leases,
    changes: tokio::sync::broadcast::Sender<String>,
    pairs: Arc<runtime::pairs::Pairs>,
    policy: Arc<human::policy::Policy>,
    inventory: Arc<watch::Inventory>,
    events: events::Bus,
    client: Client,
    agents: Api<Agent>,
    runs: Api<AgentRun>,
    schedules: Api<AgentSchedule>,
    db: Arc<database::Database>,
    root: String,
    directory: memory::SharedStore,
}
fn main() -> Result<()> {
    if std::env::args().nth(1).as_deref() == Some("agent-backup") {
        return backup::snapshot::run_agent();
    }
    if std::env::args().nth(1).as_deref() == Some("backup") {
        return backup::snapshot::run();
    }
    if std::env::args().nth(1).as_deref() == Some("transfer") {
        return identity::offline();
    }
    if std::env::args().nth(1).as_deref() == Some("tool-plan") {
        return runtime::plan::cli_plan();
    }
    serve()
}
#[tokio::main]
async fn serve() -> Result<()> {
    services::init()?;
    match std::env::args().nth(1).as_deref() {
        Some("storage-node") => return runtime::pool::serve().await,
        Some("gateway") => return human::gateway::serve().await,
        Some("verify-mirrors") => return runtime::archive::verify_mirrors().await,
        Some("verify-accounts") => return runtime::archive::verify_accounts().await,
        _ => {}
    }
    if std::env::args().nth(1).as_deref() == Some("crds") {
        for crd in [
            crate::resources::agent_crd(),
            AgentProfile::crd(),
            AgentTrust::crd(),
            revision::crd(),
            AgentRun::crd(),
            AgentSchedule::crd(),
            GroveRoleBinding::crd(),
            GroveGroup::crd(),
            WakeDemand::crd(),
            crate::backup::GroveBackup::crd(),
            crate::backup::agent::GroveAgentBackup::crd(),
        ] {
            print!("---\n{}", serde_yaml::to_string(&crd)?);
        }
        return Ok(());
    }
    if let Some(mode @ ("receipt" | "history" | "revision")) = std::env::args().nth(1).as_deref() {
        let key = std::env::args()
            .nth(2)
            .ok_or_else(|| anyhow::anyhow!("missing UID"))?;
        let conn = rusqlite::Connection::open_with_flags(
            "/data/agent.db",
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        if mode == "revision" {
            println!(
                "{}",
                serde_json::to_string_pretty(&revision::audit(&conn, &key)?)?
            );
        } else if mode == "receipt" {
            let receipt: String =
                conn.query_row("SELECT receipt FROM runtime WHERE run=?", [key], |r| {
                    r.get(0)
                })?;
            println!("{receipt}");
        } else {
            let mut stmt=conn.prepare("SELECT uid,phase,strftime('%Y-%m-%dT%H:%M:%S',admitted,'unixepoch'),trigger,receipt,(select max(at) from transitions where transitions.run=uid)-admitted,(select revision from run_revisions where run_revisions.run=uid) FROM runs JOIN provenance ON uid=provenance.run JOIN runtime ON uid=runtime.run WHERE agent=? ORDER BY admitted DESC LIMIT 30")?;
            let mut rows = stmt.query([key])?;
            let mut result = serde_json::Map::new();
            while let Some(row) = rows.next()? {
                let receipt: serde_json::Value =
                    serde_json::from_str(&row.get::<_, Option<String>>(4)?.unwrap_or("{}".into()))?;
                result.insert(row.get(0)?,serde_json::json!({"revision":row.get::<_,Option<String>>(6)?,"seconds":row.get::<_,Option<i64>>(5)?,"status":row.get::<_,String>(1)?,"started":format!("{}+00:00",row.get::<_,String>(2)?),"trigger":row.get::<_,String>(3)?,"memory_changes":receipt["memory_changes"]}));
            }
            println!("{}", serde_json::Value::Object(result));
        }
        return Ok(());
    }
    resources::load_bindings()?;
    let client = Client::try_default().await?;
    if let Ok(ns) = std::env::var("GROVE_NAMESPACE") {
        ensure!(client.default_namespace() == ns, "wrong namespace");
    }
    let agents: Api<Agent> = Api::default_namespaced(client.clone());
    let root = agents.get(ROOT).await?;
    ensure!(
        root.spec.owner.is_none() && root.finalizers().contains(&FINAL.to_string()),
        "unprotected root"
    );
    let mut db = db::open("/data/agent.db", &root.id())?;
    identity::initialize(db.connection())?;
    identity::bind(db.connection(), &root)?;
    let reconcile_concurrency = std::env::var("GROVE_RECONCILE_CONCURRENCY")
        .unwrap_or_else(|_| "8".into())
        .parse::<usize>()?;
    ensure!(
        (1..=64).contains(&reconcile_concurrency),
        "reconciliation concurrency must be 1..64"
    );
    let mut app = App {
        backup_claim: None,
        reconcile_concurrency,
        agent_lookup_timeout: std::env::var("GROVE_AGENT_LOOKUP_TIMEOUT_SECONDS")
            .unwrap_or_else(|_| "60".into())
            .parse()?,
        sts: sts::Issuer::load(db.connection())?,
        leases: Default::default(),
        changes: tokio::sync::broadcast::channel(256).0,
        pairs: Arc::new(runtime::pairs::Pairs::new(runtime::concurrency()?)),
        policy: Default::default(),
        inventory: Default::default(),
        events: events::attach(&mut db),
        directory: memory::SharedStore::directory(
            db.connection(),
            "/data/directory.git".into(),
            &root.id(),
        )?,
        agents,
        runs: Api::default_namespaced(client.clone()),
        schedules: Api::default_namespaced(client.clone()),
        client,
        db: Arc::new(database::Database::new(db)),
        root: root.id(),
    };
    app.inventory.created(&root);
    if demand::separated() {
        demand::idle()?;
    }
    runtime::init().await?;
    revision::start_gc(app.clone())?;
    backup::start(&mut app)?;
    let tools = runtime::settings()?;
    let metrics = tokio::net::TcpListener::bind("0.0.0.0:9098").await?;
    let monitor = axum::Router::new()
        .route("/metrics", axum::routing::get(api::metrics))
        .with_state(app.clone());
    let listener = tokio::net::TcpListener::bind("0.0.0.0:8080").await?;
    let observers = tokio::net::TcpListener::bind("127.0.0.1:9099").await?;
    let stream = events::router(app.events.clone())
        .into_make_service_with_connect_info::<std::net::SocketAddr>();
    let mailbox = human::listen(app.clone());
    // The controller is polled directly. Require the same Send guarantee as
    // spawned tasks so it cannot suspend with a StoreGuard.
    fn check_send<T: Send>(task: T) -> T {
        task
    }
    tokio::select! {
    r=check_send(mailbox)=>r?,
    r=check_send(human::trust::monitor(&app))=>r?,
    r=check_send(human::issuer::serve(app.clone()))=>r?,
    r=axum::serve(observers,stream).into_future()=>r?,
    r=axum::serve(metrics,monitor).into_future()=>r?,
    r=axum::serve(listener,api::router(app.clone())).into_future()=>r?,
    r=runtime::pairs::watch_status(app.clone())=>r?,
    r=runtime::archive::run(tools.clone())=>r?,
    r=runtime::archive::private_mirrors(app.client.clone(),tools.clone())=>r?,
    r=runtime::statistics::collect(app.client.clone(),tools,&app.pairs.stats)=>r?,
    _=check_send(watch::controller(app.clone()))=>anyhow::bail!("reconciler stopped")
    }
    Ok(())
}
use std::future::IntoFuture;
#[cfg(test)]
mod tests;

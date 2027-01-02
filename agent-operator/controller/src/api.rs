mod descendants;
use crate::feedback::{failure, Invalid};
use crate::{db, resources::*, App};
use agent_operator::authority::{
    can_delegate,
    Cap::{self, *},
};
use agent_operator::store::{Outgoing, Policy};
use anyhow::{anyhow, bail, ensure, Context, Result};
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use kube::{
    api::{DeleteParams, ListParams, PostParams},
    ResourceExt,
};
use rusqlite::OptionalExtension;
use serde_json::{json, Value};
use uuid::Uuid;

pub fn router(app: App) -> Router {
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/v1/call", post(request))
        .route(
            "/v1/runtime",
            post(crate::artifacts::endpoint)
                .layer(axum::extract::DefaultBodyLimit::max(4 * 1024 * 1024)),
        )
        .with_state(app)
}
pub async fn metrics(State(app): State<App>) -> Result<String, StatusCode> {
    let mut text = app
        .db
        .metrics
        .render()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    text.push_str(
        &app.inventory
            .reconciliation
            .metrics()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
    );
    crate::backup::metrics(&mut text);
    app.pairs.stats.append(&mut text);
    Ok(text)
}
async fn request(State(app): State<App>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let Some(token) = headers
        .get("authorization")
        .and_then(|s| s.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
    else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if matches!(body["action"].as_str(), Some("identity" | "exchange")) {
        return crate::sts::endpoint(&app, crate::sts::Member::Tools, token, body).await;
    }
    match dispatch(&app, token, body).await {
        Ok(value) => Json(value).into_response(),
        Err(error) => failure(error),
    }
}
fn field<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str()
        .context(Invalid::Input("Provide all required text fields."))
}
fn id() -> String {
    Uuid::new_v4().simple().to_string()
}
fn requested_definition(input: &Value, caps: &[Cap]) -> Result<Definition> {
    let mut definition: Definition =
        serde_json::from_value(input.clone()).context(Invalid::Input(
            "Supply a definition with instructions and arrays of profile or capability names.",
        ))?;
    let effective = definition.effective().context(Invalid::Input(
        "Check profile and capability names and provide nonempty instructions of at most 32768 bytes.",
    ))?;
    ensure!(can_delegate(caps, &effective.grants), "cannot delegate");
    // An agent can delegate only the grants checked now. A mutable profile
    // reference must never give its child new authority after a later edit.
    if definition.has_dynamic_profile() {
        definition.profiles.clear();
        definition.allow = Default::default();
        definition.capabilities = effective
            .grants
            .into_iter()
            .map(crate::resources::label)
            .collect();
        definition.disallow.capabilities = effective.disallow;
        definition.hints = effective.hints;
    }
    Ok(definition)
}
#[test]
fn profile_delegation_cannot_gain_new_grants() {
    use crate::resources::{profile, AgentProfile};
    use kube::runtime::watcher::Event;
    let make = |name: &str| {
        AgentProfile::new(
            "child-test",
            serde_json::from_value(json!({
                "allow":{"capabilities":[name]},"hints":[{"title":"Usage","text":"Help"}]
            }))
            .unwrap(),
        )
    };
    profile::apply(Event::Applied(make("message.send")));
    let request = json!({"instructions":"assist","profiles":["child-test"]});
    let caps = [Cap::Delegate(1), Cap::MessageSend];
    let child = requested_definition(&request, &caps).unwrap();
    profile::apply(Event::Applied(make("agents.manageAll")));
    assert!(requested_definition(&request, &caps).is_err());
    assert_eq!(child.caps(&[]).unwrap(), vec![Cap::MessageSend]);
    assert_eq!(child.hints[0].title, "Usage");
    profile::apply(Event::Deleted(make("agents.manageAll")));
}
struct LiveAgent {
    agent: Agent,
    route: std::sync::Arc<crate::watch::Route>,
}
impl LiveAgent {
    async fn get(app: &App, uid: &str) -> Result<Self> {
        let route = app.inventory.route(uid).context("unknown agent")?;
        let agent = live_agent(app, uid, &route.name)
            .await?
            .filter(|a| a.metadata.deletion_timestamp.is_none())
            .context("unknown agent")?;
        Ok(Self { agent, route })
    }

    fn check(&self, app: &App) -> Result<()> {
        ensure!(
            app.inventory
                .route(&self.agent.id())
                .is_some_and(|current| std::sync::Arc::ptr_eq(&current, &self.route)),
            "agent changed"
        );
        Ok(())
    }
}
fn manages(caps: &[Cap], caller: &str, owner: Option<&str>, schedule: bool) -> bool {
    let (own, all) = if schedule {
        (ScheduleAgents, ManageAllSchedules)
    } else {
        (ManageAgents, ManageAllAgents)
    };
    caps.contains(&all) || owner == Some(caller) && caps.contains(&own)
}
fn policy<'a>(agent: &'a str, caps: &'a [Cap]) -> Policy<'a> {
    Policy {
        agent,
        caps,
        suspended: false,
    }
}
async fn live_agent(app: &App, uid: &str, name: &str) -> Result<Option<Agent>> {
    let current = app.agents.get_opt(name).await?.filter(|a| a.id() == uid);
    if current.is_none() {
        app.inventory.forget_created_agent(uid);
    }
    Ok(current)
}

async fn live_schedule(app: &App, uid: &str, name: &str) -> Result<Option<AgentSchedule>> {
    let current = app
        .schedules
        .get_opt(name)
        .await?
        .filter(|s| s.uid().as_deref() == Some(uid) && s.metadata.deletion_timestamp.is_none());
    if current.is_none() {
        app.inventory.forget_created_schedule(uid);
    }
    Ok(current)
}

// Discovery is advisory. Every later action checks the acting agent's live grants.
async fn find_ancestor(app: &App, caller: &Agent, input: &Value) -> Result<Value> {
    let names: Vec<String> = serde_json::from_value(input["capabilities"].clone())
        .context(Invalid::Input("Supply an array of capability names."))?;
    let delegate = match input.get("delegatable") {
        None => false,
        Some(v) => v
            .as_bool()
            .context(Invalid::Input("Use a boolean for delegatable."))?,
    };
    ensure!(
        delegate || !names.is_empty(),
        Invalid::Input("Supply at least one capability or set delegatable to true.")
    );
    let requested = resolve_capabilities(&names)
        .context(Invalid::Input("Check the requested capability names."))?;
    let mut seen = std::collections::HashSet::from([caller.id()]);
    let mut next = caller.spec.owner.clone();
    while let Some(uid) = next {
        ensure!(seen.insert(uid.clone()), "ownership cycle");
        let parent = LiveAgent::get(app, &uid).await?;
        parent.check(app)?;
        let agent = parent.agent;
        if agent.enabled() {
            let caps = agent.caps()?;
            let matches = if delegate {
                can_delegate(&caps, &requested)
            } else {
                requested.iter().all(|c| caps.contains(c))
            };
            if matches {
                return Ok(
                    json!({"ancestor":{"id":uid,"name":agent.name_any(),"distance":seen.len()-1}}),
                );
            }
        }
        next = agent.spec.owner;
    }
    Ok(json!({"ancestor":null}))
}

async fn list_agents(app: &App, owner: &str, caps: &[Cap]) -> Result<Vec<Value>> {
    let mut rows = Vec::new();
    let mut append = |a: Agent| {
        if !a.spec.retired && manages(caps, owner, a.spec.owner.as_deref(), false) {
            rows.push(json!({"id":a.id(),"name":a.name_any(),"suspended":a.spec.suspended}));
        }
    };
    if caps.contains(&ManageAllAgents) {
        let mut params = ListParams::default().limit(100);
        loop {
            let page = app.agents.list(&params).await?;
            for a in page.items {
                append(a);
            }
            let Some(next) = page.metadata.continue_.filter(|s| !s.is_empty()) else {
                break;
            };
            params = params.continue_token(&next);
        }
    } else if caps.contains(&ManageAgents) {
        let mut keys = app
            .inventory
            .owned_agents(owner)
            .context("agent watch initializing")?;
        keys.sort_unstable_by(|a, b| a.1.cmp(&b.1));
        // Ownership may change, or a name may be reused, before watch delivery.
        for (uid, name) in keys {
            if let Some(a) = live_agent(app, &uid, &name).await? {
                append(a);
            }
        }
    }
    Ok(rows)
}

async fn list_schedules(app: &App, owner: &str, caps: &[Cap]) -> Result<Vec<Value>> {
    let mut rows = Vec::new();
    let mut append = |s: AgentSchedule| {
        if s.metadata.deletion_timestamp.is_none()
            && (manages(caps, owner, s.spec.owner.as_deref(), true)
                || (caps.contains(&ScheduleSelf) && s.spec.is_self_schedule(owner)))
        {
            rows.push(json!({"id":s.uid(),"spec":s.spec}));
        }
    };
    if caps.contains(&ManageAllSchedules) {
        let mut params = ListParams::default().limit(100);
        loop {
            let page = app.schedules.list(&params).await?;
            for s in page.items {
                append(s);
            }
            let Some(next) = page.metadata.continue_.filter(|s| !s.is_empty()) else {
                break;
            };
            params = params.continue_token(&next);
        }
    } else if caps.contains(&ScheduleAgents) || caps.contains(&ScheduleSelf) {
        let mut keys = app
            .inventory
            .owned_schedules(owner)
            .context("schedule watch initializing")?;
        keys.sort_unstable_by(|a, b| a.1.cmp(&b.1));
        for (uid, name) in keys {
            if let Some(s) = live_schedule(app, &uid, &name).await? {
                append(s);
            }
        }
    }
    Ok(rows)
}

pub(crate) async fn dispatch(app: &App, token: &str, b: Value) -> Result<Value> {
    // Keep the large action state machine off the caller’s async stack.
    Box::pin(dispatch_action(app, token, b)).await
}

async fn dispatch_action(app: &App, token: &str, b: Value) -> Result<Value> {
    let op = b["action"]
        .as_str()
        .ok_or_else(|| anyhow!("missing action"))?;
    let bootstrap = matches!(op, "seed" | "seed_applied" | "permissions");
    let (ident, unobserved) = {
        let guard = app.db.lock().await;
        let ident = db::authenticate(&guard, token, bootstrap)?;
        let names = if matches!(op, "spawn" | "invoke") {
            app.inventory.unobserved_children(&ident.run)
        } else {
            Vec::new()
        };
        (ident, names)
    };
    let who = ident.session();
    let target = b["target"].as_str().unwrap_or("");
    let caller = LiveAgent::get(app, who.agent).await?;
    for name in unobserved {
        let child = app.runs.get_opt(&name).await?;
        if child.is_none_or(|r| {
            r.spec.parent_run.as_deref() != Some(who.run) || crate::reconcile::terminal(&r.status)
        }) {
            app.inventory.release_unobserved(who.run, &name);
        }
    }
    let schedule = if matches!(op, "modify_schedule" | "delete_schedule") {
        let name = app
            .inventory
            .schedule_name(target)
            .context("unknown schedule")?;
        Some(
            live_schedule(app, target, &name)
                .await?
                .context("unknown schedule")?,
        )
    } else {
        None
    };
    let other = if op == "modify_schedule" {
        let uid = schedule
            .as_ref()
            .and_then(|s| s.spec.invocation.agent_uid.as_deref())
            .context("unknown agent")?;
        if uid == who.agent {
            None
        } else {
            Some(LiveAgent::get(app, uid).await?)
        }
    } else if !target.is_empty()
        && target != who.agent
        && matches!(
            op,
            "send_message"
                | "directory_read"
                | "invoke"
                | "schedule"
                | "modify_agent"
                | "delete_agent"
                | "revoke"
                | "restore"
        )
    {
        Some(LiveAgent::get(app, target).await?)
    } else {
        None
    };
    // A revocation serializes with calls by its target, including their
    // Kubernetes writes. Unrelated agents can keep using the database.
    let mut keys = vec![who.agent];
    if matches!(
        op,
        "modify_agent"
            | "delete_agent"
            | "revoke"
            | "restore"
            | "invoke"
            | "schedule"
            | "modify_schedule"
    ) {
        if let Some(a) = &other {
            keys.push(a.agent.metadata.uid.as_deref().context("missing UID")?);
        }
    }
    keys.sort_unstable();
    keys.dedup();
    let mut guards = Vec::with_capacity(keys.len());
    for key in keys {
        guards.push(app.db.agents.lock(key).await);
    }
    // Keep Kubernetes reads outside SQLite serialization. Revalidate both
    // the session and any concurrent operator edits at admission.
    let lookup = |uid: &str| -> Result<&Agent> {
        if uid == who.agent {
            return Ok(&caller.agent);
        }
        other
            .as_ref()
            .filter(|a| a.agent.id() == uid)
            .map(|a| &a.agent)
            .context("unknown agent")
    };
    let root = who.agent == app.root;
    let search = b["search"].as_str().unwrap_or("");
    let after = b["after"].as_i64().unwrap_or(0);
    let revalidate = |store: &agent_operator::store::Store| -> Result<()> {
        caller.check(app)?;
        if let Some(a) = &other {
            a.check(app)?;
        }
        let current = db::authenticate(store, token, false)?;
        ensure!(
            current.run == who.run && current.agent == who.agent && current.grant == ident.grant,
            "session expired"
        );
        Ok(())
    };
    let (execution, caps, hops) = {
        let mut db = app.db.lock().await;
        caller.check(app)?;
        if let Some(a) = &other {
            a.check(app)?;
        }
        let mut execution = caller.agent.clone();
        if let Some(rev) = crate::revision::for_run(db.connection(), who.run)? {
            rev.apply(&mut execution)?;
        }
        let me = &execution;
        ensure!(
            !me.spec.retired
                || !matches!(
                    op,
                    "spawn" | "invoke" | "schedule" | "schedule_self" | "directory_publish"
                ),
            "agent retiring"
        );
        let caps = me.caps()?;
        let fresh = db::authenticate(&db, token, bootstrap)?;
        ensure!(
            fresh.run == who.run && fresh.agent == who.agent,
            "session expired"
        );
        ensure!(
            ident.grant == me.fingerprint() && me.metadata.deletion_timestamp.is_none(),
            "identity changed"
        );
        let message = || {
            b["message"]
                .as_i64()
                .ok_or_else(|| anyhow!(Invalid::Input("Provide a numeric message ID.")))
        };
        let allowed = db
            .connection()
            .query_row(
                "SELECT tools FROM run_tools WHERE run=?",
                [who.run],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .map(|v| serde_json::from_str::<Vec<String>>(&v))
            .transpose()?;
        if bootstrap {
            ensure!(ident.grant == me.fingerprint(), "grant changed");
            if op == "permissions" {
                return Ok(json!({"actions":actions(&caps,root),"tools":allowed}));
            }
            let k = me.name_any();
            if op == "seed_applied" {
                db.connection()
                    .execute("DELETE FROM seeds WHERE key=?", [k])?;
                return Ok(json!({}));
            }
            return Ok(
                match db
                    .connection()
                    .query_row("SELECT docs FROM seeds WHERE key=?", [k], |r| {
                        r.get::<_, String>(0)
                    })
                    .optional()?
                {
                    Some(d) => serde_json::from_str(&d)?,
                    None => json!({}),
                },
            );
        }
        if let Some(tools) = &allowed {
            ensure!(
                tools.iter().any(|t| t.strip_prefix("agents.") == Some(op)),
                "tool not selected"
            );
        }
        let hops = db.check_session(who)?;
        // Synchronous tools finish and audit under one SQLite acquisition.
        let mut out = json!({"ok":true});
        let mut handled = true;
        match op {
            "get_self" => {
                let count:i64=db.connection().query_row("SELECT count(*) FROM messages LEFT JOIN receipts ON message=id WHERE destination=? AND message IS NULL",[who.agent],|r|r.get(0))?;
                out = json!({"id":who.agent,"name":me.name_any(),"parent":me.spec.owner,"pending":count,"doodles":crate::appearance::doodle::collect(me.annotations().iter()),"appearance":crate::avatar::current(me),"capabilities":caps.iter().copied().map(label).collect::<Vec<_>>()});
            }
            "render_avatar" => out = crate::avatar::render(me, &b)?,
            "get_run" | "run_status" => {
                let run = if op == "get_run" { who.run } else { target };
                let (agent,phase,parent,remaining,receipt):(String,String,Option<String>,u8,Option<String>)=db.connection().query_row(
 "SELECT agent,phase,parent,hops,receipt FROM runs LEFT JOIN runtime ON uid=run WHERE uid=?",[run],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)))?;
                let parent_agent = parent
                    .as_ref()
                    .map(|p| {
                        db.connection()
                            .query_row("SELECT agent FROM runs WHERE uid=?", [p], |r| {
                                r.get::<_, String>(0)
                            })
                    })
                    .transpose()?;
                ensure!(
                    root || agent == who.agent || parent_agent.as_deref() == Some(who.agent),
                    "private run"
                );
                let answer = receipt
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .map(|x| x["answer"].clone());
                let origin=db.connection().query_row("SELECT trigger,admitted,schedule FROM provenance WHERE run=?",[run],|r|Ok(json!({"trigger":r.get::<_,String>(0)?,"admitted":r.get::<_,i64>(1)?,"schedule":r.get::<_,Option<String>>(2)?}))).optional()?;
                out = json!({"origin":origin,"run":run,"agent":agent,"phase":phase,"parentRun":parent,"remainingHops":remaining,"result":answer});
            }
            "list_unread" | "list_messages" | "search_messages" => {
                out = json!({"messages":db.list(who,after,op=="list_unread",search)?})
            }
            "list_threads" => out = json!({"threads":db.threads(who,b["before"].as_i64())?}),
            "read_message" => out = json!({"body":db.read(who,message()?)?}),
            "read_thread" => out = json!({"messages":db.read_thread(who,message()?,after)?}),
            "send_message" | "reply" => {
                let text = field(&b, "body")?;
                ensure!(
                    text.len() <= 32768 && !text.trim().is_empty(),
                    Invalid::Input("Use a nonempty message of at most 32768 bytes.")
                );
                let to = if op == "reply" {
                    let id = message()?;
                    let recipient:Option<String>=db.connection().query_row(
                        "SELECT CASE WHEN source=?1 THEN destination ELSE source END FROM messages WHERE id=?2 AND (source=?1 OR destination=?1)",
                        rusqlite::params![who.agent,id],|r|r.get(0)).optional()?;
                    ensure!(
                        !recipient
                            .as_deref()
                            .and_then(|id| app.inventory.route(id))
                            .is_some_and(|r| r.retired),
                        "agent permanently retired"
                    );
                    Outgoing::Reply { message: id }
                } else {
                    ensure!(!lookup(target)?.spec.retired, "agent permanently retired");
                    let subject = field(&b, "subject")?;
                    ensure!(
                        subject.len() <= 256,
                        Invalid::Input("Keep the subject within 256 bytes.")
                    );
                    if let Some(original) = b.get("forward") {
                        Outgoing::Forward {
                            destination: target,
                            subject,
                            original: original
                                .as_i64()
                                .context(Invalid::Input("Use the incoming human message ID."))?,
                        }
                    } else {
                        Outgoing::Start {
                            destination: target,
                            subject,
                        }
                    }
                };
                // Let the store validate the operation before exposing a hop diagnostic.
                let sent = match db.send(who, policy(who.agent, &caps), to, text) {
                    Err(agent_operator::store::Error::Exhausted) => {
                        return Err(if hops == 0 {
                            Invalid::RunHopsExhausted
                        } else {
                            Invalid::MessageHopsExhausted
                        }
                        .into());
                    }
                    result => result?,
                };
                out = json!({"id":sent});
            }
            "cancel_run" => {
                db.cancel(who, target)?;
                let agent: String = db.connection().query_row(
                    "SELECT agent FROM runs WHERE uid=?",
                    [target],
                    |r| r.get(0),
                )?;
                let _ = crate::watch::AGENT_CHANGES.send(agent);
            }
            "list_runs" => {
                ensure!(root, "root only");
                let mut stmt = db.connection().prepare(db::ACTIVE_RUNS)?;
                let rows=stmt.query_map([after],|r|Ok(json!({"id":r.get::<_,String>(0)?,"agent":r.get::<_,String>(1)?,"phase":r.get::<_,String>(2)?,"ageSeconds":r.get::<_,Option<i64>>(3)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;
                out = json!({"runs":rows});
            }
            _ => handled = false,
        }
        if handled {
            db::audit(&db, who, op, target)?;
            return Ok(out);
        }
        (execution, caps, hops)
    };
    let me = &execution;
    let mut validate_result = false;
    let mut out = json!({"ok":true});
    match op {
        "read_agent_memory" => {
            drop(guards);
            let selection = descendants::Selection {
                source: target.to_owned(),
                revision: serde_json::from_value(b["revision"].clone())?,
                paths: serde_json::from_value(b["paths"].clone())?,
            };
            let snapshot =
                descendants::snapshot(app, &caller.agent, &caps, selection, MemoryReadDescendants)
                    .await?;
            let db = app.db.lock().await;
            revalidate(&db)?;
            snapshot.check(app)?;
            db::audit(&db, who, op, &snapshot.source)?;
            return Ok(
                json!({"source":snapshot.source,"revision":snapshot.revision,"documents":snapshot.documents}),
            );
        }
        "find_ancestor" => {
            out = find_ancestor(app, &caller.agent, &b).await?;
            validate_result = true;
        }
        "pin_doodle" => {
            out = crate::avatar::pin(app, me, &b).await?;
        }
        "update_avatar" => {
            out = crate::avatar::update(app, me, &b).await?;
        }
        "directory_publish" | "directory_remove" => {
            let (id, body, revision) = if op == "directory_publish" {
                ensure!(caps.contains(&DirectoryPublish), "missing grant");
                let revision = b
                    .get("revision")
                    .map(|_| field(&b, "revision"))
                    .transpose()?
                    .unwrap_or("");
                (who.agent, Some(field(&b, "body")?), revision)
            } else {
                ensure!(root, "root only");
                (target, None, field(&b, "revision")?)
            };
            // Enqueue in admission order. No lock is needed to wait for Git.
            let result = app
                .directory
                .enqueue(id, body, Some(revision), who.agent, who.run)?;
            drop(guards);
            out = result.await??;
        }
        "directory_read" | "directory_list" | "directory_search" | "directory_history" => {
            drop(guards);
            let store = app.directory.clone();
            out = match op {
                "directory_read" => {
                    let uid = if target.is_empty() { who.agent } else { target };
                    let a = lookup(uid)?;
                    let key = uid.to_owned();
                    let body = tokio::task::spawn_blocking(move || store.get(&key)).await??;
                    json!({"id":uid,"name":a.name_any(),"available":a.enabled(),"found":body.is_some(),
                        "revision":body.as_deref().map(hash).unwrap_or_default(),"body":body})
                }
                "directory_history" => {
                    ensure!(caps.contains(&DirectoryHistory), "missing grant");
                    let before = b["before"].as_str().unwrap_or_default().to_owned();
                    let limit = usize::try_from(b["limit"].as_i64().unwrap_or(10))
                        .context(Invalid::Input("Use a history limit between 1 and 25."))?;
                    tokio::task::spawn_blocking(move || store.history(&before, limit)).await??
                }
                _ => {
                    let needle = search.to_lowercase();
                    let offset = usize::try_from(after)
                        .context(Invalid::Input("Use a nonnegative offset."))?;
                    let inventory = app.inventory.clone();
                    tokio::task::spawn_blocking(move || -> Result<Value> {
                        let mut rows = vec![];
                        let mut skip = offset;
                        for (key, body) in store.snapshot()? {
                            let uid = crate::identity::current(key.strip_suffix(".md").context("invalid advertisement")?);
                            let Some(a) = inventory.route(uid) else { continue };
                            if a.deleting || !(body.to_lowercase().contains(&needle) || a.name.contains(&needle)) { continue; }
                            if skip > 0 { skip -= 1; continue; }
                            if rows.len() == 50 {
                                return Ok(json!({"next_after":offset.saturating_add(50),"entries":rows}));
                            }
                            rows.push(json!({"id":uid,"name":a.name,"available":a.available,"revision":hash(&body),"body":body}));
                        }
                        Ok(json!({"next_after":null,"entries":rows}))
                    }).await??
                }
            };
            validate_result = true;
        }
        "create_agent" | "spawn" | "invoke" | "schedule" | "schedule_self" => {
            let own = op == "schedule_self";
            let scheduled = own || op == "schedule";
            if own {
                ensure!(
                    caps.contains(&ScheduleSelf) && me.enabled(),
                    "missing grant"
                );
                ensure!(
                    b.as_object()
                        .is_some_and(|fields| fields.keys().all(|key| matches!(
                            key.as_str(),
                            "action" | "cron" | "timezone" | "task" | "tools"
                        ))),
                    Invalid::Input(
                        "Use only cron, timezone, task and optional tools for a self-schedule."
                    )
                );
            } else if scheduled {
                ensure!(caps.contains(&ScheduleAgents), "missing grant");
            }
            let selected: Option<Vec<String>> = serde_json::from_value(b["tools"].clone())
                .context(Invalid::Input("Use an array of tool names."))?;
            if let Some(tools) = &selected {
                ensure!(
                    op != "create_agent",
                    Invalid::Input("Set tools on the invocation when starting a run.")
                );
                validate_tools(tools).context(Invalid::Input(
                    "Use up to 256 exact server.tool names, each at most 128 bytes.",
                ))?;
            }
            let task = if op == "create_agent" {
                String::new()
            } else {
                let task = field(&b, "task")?;
                Invocation::named("check".into(), task.into())
                    .validate()
                    .context(Invalid::Input(
                        "Provide a nonempty task of at most 32768 bytes.",
                    ))?;
                task.into()
            };
            let mut schedule = if scheduled {
                let spec = AgentScheduleSpec {
                    invocation: Invocation::named(target.into(), task.clone()),
                    cron: field(&b, "cron")?.into(),
                    timezone: field(&b, "timezone")?.into(),
                    suspended: false,
                    owner: Some(who.agent.into()),
                    creator: Some(who.agent.into()),
                };
                spec.tick(0).context(Invalid::Input(
                    "Use a valid five-field cron expression and an IANA time zone.",
                ))?;
                Some(spec)
            } else {
                None
            };
            ensure!(
                (target.is_empty() && op != "invoke")
                    || (!target.is_empty() && matches!(op, "invoke" | "schedule")),
                Invalid::Input(
                    "Supply a target UID for invoke. Only invoke and schedule accept a target."
                )
            );
            if matches!(op, "spawn" | "invoke") {
                ensure!(app.inventory.child_available(who.run), Invalid::Capacity);
            }
            let temporary = match b.get("temporary") {
                Some(v) => v
                    .as_bool()
                    .context(Invalid::Input("Use a boolean for temporary."))?,
                None => false,
            };
            let named = b.get("name").is_some();
            let sharing = b.get("access").is_some();
            ensure!(
                b.get("snapshot").is_none() && b.get("paths").is_none(),
                Invalid::Input("Only explicit initial documents are supported.")
            );
            let seeded = b.get("documents").is_some() || b.get("memory").is_some();
            ensure!(
                !seeded || (target.is_empty() && !own),
                Invalid::Input("Memory can only initialize a new agent.")
            );
            ensure!(
                b.get("memory").is_none() || b.get("documents").is_none(),
                Invalid::Input("Choose a memory source or explicit documents.")
            );
            ensure!(
                !(named || sharing) || (op == "create_agent" && !seeded),
                Invalid::Input("Use name and access only on create_agent without a memory seed.")
            );
            ensure!(
                !temporary || (op == "spawn" && selected.is_some() && !seeded),
                Invalid::Input("Temporary spawns require explicit tools and no memory seed.")
            );
            let run_name = format!("{}-{}", if temporary { "temporary" } else { "run" }, id());
            // Serialize orphan recovery against the gap between child and run creation.
            let _launch = if temporary {
                Some(app.db.anonymous.lock(&run_name).await)
            } else {
                None
            };
            let mut cloned = None;
            let child = if own {
                me.clone()
            } else if !target.is_empty() {
                let a = lookup(target)?;
                ensure!(
                    a.id() != who.agent && a.enabled() && can_delegate(&caps, &a.caps()?),
                    "target denied"
                );
                a.clone()
            } else {
                let definition = requested_definition(&b["definition"], &caps)?;
                if temporary {
                    ensure!(
                        !definition
                            .caps(&[])?
                            .iter()
                            .any(|c| matches!(c, Delegate(_))),
                        Invalid::Input("Temporary children cannot delegate.")
                    );
                }
                let name = if named {
                    let name = field(&b, "name")?;
                    ensure!(
                        (1..=63).contains(&name.len())
                            && !name.starts_with('-')
                            && !name.ends_with('-')
                            && name
                                .bytes()
                                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
                            && !reserved_name(name)
                            && !name.starts_with("child-")
                            && !name.starts_with("anon-"),
                        Invalid::Input(
                            "Choose a non-reserved DNS label without the child- or anon- prefix."
                        )
                    );
                    name.to_owned()
                } else {
                    format!("child-{}", id())
                };
                let mut docs = Documents::new();
                let mut source_snapshot = None;
                if let Some(raw) = b.get("memory") {
                    let selection = serde_json::from_value(raw.clone()).context(Invalid::Input(
                        "Provide a memory source UID or self, optional revision and paths.",
                    ))?;
                    let mut snapshot = descendants::snapshot(
                        app,
                        &caller.agent,
                        &caps,
                        selection,
                        MemoryCloneDescendants,
                    )
                    .await?;
                    docs = std::mem::take(&mut snapshot.documents);
                    cloned = Some(json!({"source":snapshot.source,"revision":snapshot.revision}));
                    source_snapshot = Some(snapshot);
                }
                if b.get("documents").is_some() {
                    docs.extend(
                        serde_json::from_value::<Documents>(b["documents"].clone()).context(
                            Invalid::Input("Supply documents as a map of Markdown paths to text."),
                        )?,
                    );
                }
                let origin = {
                    let db = app.db.lock().await;
                    revalidate(&db)?;
                    if let Some(source) = source_snapshot {
                        source.check(app)?;
                        db::audit(&db, who, "clone_memory", &source.source)?;
                    }
                    if !docs.is_empty() {
                        db::seed(&db, &name, &docs)?;
                    }
                    if sharing {
                        let access = &b["access"];
                        let message = access["message"]
                            .as_i64()
                            .context(Invalid::Input("Supply an incoming message ID."))?;
                        let role = field(access, "role")?;
                        ensure!(
                            matches!(role, "user" | "operator")
                                && access.as_object().is_some_and(|o| o.len() == 2),
                            Invalid::Input(
                                "Access requires only message and role (user or operator)."
                            )
                        );
                        let human:String=db.connection().query_row(
                            "SELECT original.source FROM messages incoming
                             LEFT JOIN message_forwards f ON f.message=incoming.id
                             JOIN messages original ON original.id=coalesce(f.original,incoming.id)
                             JOIN grove_users u ON u.human=original.source
                             WHERE incoming.id=? AND incoming.destination=? AND original.sender_run IS NULL AND u.suspended=0",
                            rusqlite::params![message,who.agent], |r|r.get(0))?;
                        Some(crate::reconcile::Origin::Share {
                            human,
                            operator: role == "operator",
                        })
                    } else {
                        temporary.then_some(crate::reconcile::Origin::Temporary(&run_name, who.run))
                    }
                };
                app.create_labeled_agent(&name, definition, who.agent, who.agent, None, origin)
                    .await?
            };
            let mut inv = Invocation::named(child.id(), task);
            inv.tools = selected;
            out = json!({"agent":child.id()});
            if let Some(info) = cloned {
                out["memory"] = info;
            }
            if let Some(ref mut s) = schedule {
                s.invocation = inv;
                let mut obj = AgentSchedule::new(&format!("schedule-{}", id()), s.clone());
                obj.metadata.finalizers = Some(vec![FINAL.into()]);
                let created = app.schedules.create(&PostParams::default(), &obj).await?;
                app.inventory.created_schedule(&created);
                out["schedule"] = json!(created.uid());
            } else if op != "create_agent" {
                let mut spec = AgentRunSpec::new(inv);
                spec.parent_run = Some(who.run.into());
                spec.hops = Some(hops);
                spec.grant = Some(child.fingerprint());
                let submitted = app.submit_current(&run_name, spec, &child).await;
                if temporary && submitted.is_err() && app.runs.get_opt(&run_name).await?.is_none() {
                    app.retire_temporary(&child).await?;
                }
                out["run"] = json!(submitted?.uid());
            }
        }
        "modify_agent" | "delete_agent" | "revoke" | "restore" => {
            let mut obj = lookup(target)?.clone();
            ensure!(!obj.spec.retired, "agent permanently retired");
            ensure!(target != app.root && target != who.agent, "protected agent");
            if matches!(op, "revoke" | "restore") {
                ensure!(root, "root only");
                let grant = field(&b, "capability")?;
                obj.spec.revoked.retain(|x| x != grant);
                if op == "revoke" {
                    obj.spec.revoked.push(grant.into());
                }
                obj.caps()?;
            } else {
                ensure!(
                    manages(&caps, who.agent, obj.spec.owner.as_deref(), false),
                    "not owner"
                );
                if op == "delete_agent" {
                    app.agents
                        .delete(&obj.name_any(), &delete_uid(target))
                        .await?;
                    app.inventory.edited(target, None);
                } else {
                    if let Some(v) = b["suspended"].as_bool() {
                        obj.spec.suspended = v;
                    }
                    if !b["definition"].is_null() {
                        obj.spec.definition = requested_definition(&b["definition"], &caps)?;
                    }
                }
            }
            if op != "delete_agent" {
                let updated = app
                    .agents
                    .replace(&obj.name_any(), &PostParams::default(), &obj)
                    .await?;
                app.inventory.edited(target, Some(&updated));
            }
        }
        "list_agents" | "list_schedules" => {
            drop(guards);
            let result = if op == "list_agents" {
                json!({"agents":list_agents(app, who.agent, &caps).await?})
            } else {
                json!({"schedules":list_schedules(app, who.agent, &caps).await?})
            };
            validate_result = true;
            out = result;
        }
        "modify_schedule" | "delete_schedule" => {
            let mut s = schedule.context("unknown schedule")?;
            let own = s.spec.is_self_schedule(who.agent) && caps.contains(&ScheduleSelf);
            ensure!(
                own || manages(&caps, who.agent, s.spec.owner.as_deref(), true),
                "unknown schedule"
            );
            if op == "delete_schedule" {
                let mut params = delete_uid(target);
                params.preconditions.as_mut().unwrap().resource_version = s.resource_version();
                app.schedules.delete(&s.name_any(), &params).await?;
                app.inventory.forget_created_schedule(target);
            } else {
                let a = lookup(s.spec.invocation.agent_uid.as_deref().unwrap_or(""))?;
                if !own {
                    ensure!(
                        a.id() != who.agent && can_delegate(&caps, &a.caps()?),
                        "cannot delegate"
                    );
                }
                ensure!(
                    s.spec.invocation.instructions.is_none(),
                    "administrator task"
                );
                if let Some(v) = b["cron"].as_str() {
                    s.spec.cron = v.into();
                }
                if let Some(v) = b["timezone"].as_str() {
                    s.spec.timezone = v.into();
                }
                if let Some(v) = b["task"].as_str() {
                    s.spec.invocation.task = v.into();
                }
                if let Some(v) = b["suspended"].as_bool() {
                    s.spec.suspended = v;
                }
                if let Some(tools) = b.get("tools") {
                    s.spec.invocation.tools = serde_json::from_value(tools.clone())
                        .context(Invalid::Input("Use an array of tool names."))?;
                }
                s.spec.invocation.validate().context(Invalid::Input(
                    "Check the task and selected tools against the schedule requirements.",
                ))?;
                s.spec.tick(0).context(Invalid::Input(
                    "Use a valid five-field cron expression and an IANA time zone.",
                ))?;
                app.schedules
                    .replace(&s.name_any(), &PostParams::default(), &s)
                    .await?;
            }
            out = json!({"schedules":[]});
        }
        _ => bail!("unknown action"),
    }
    let db = app.db.lock().await;
    if validate_result {
        revalidate(&db)?;
    }
    db::audit(&db, who, op, target)?;
    Ok(out)
}
fn delete_uid(uid: &str) -> DeleteParams {
    DeleteParams {
        preconditions: Some(kube::api::Preconditions {
            uid: Some(uid.into()),
            resource_version: None,
        }),
        ..Default::default()
    }
}

fn actions(caps: &[Cap], root: bool) -> Vec<&'static str> {
    let mut result = vec!["reply"];
    if caps.contains(&MessageSend) {
        result.push("send_message");
    }
    if caps.contains(&DirectoryHistory) {
        result.push("directory_history");
    }
    if caps.contains(&DirectoryPublish) {
        result.push("directory_publish");
    }
    if caps.contains(&MemoryReadDescendants) {
        result.push("read_agent_memory");
    }
    if can_delegate(caps, &[]) {
        result.extend(["create_agent", "spawn", "invoke"]);
        if caps.contains(&ScheduleAgents) {
            result.push("schedule");
        }
    }
    if caps.contains(&ManageAgents) || caps.contains(&ManageAllAgents) {
        result.extend(["list_agents", "modify_agent", "delete_agent"]);
    }
    if caps.contains(&ScheduleSelf) {
        result.push("schedule_self");
    }
    if caps.contains(&ScheduleSelf)
        || caps.contains(&ScheduleAgents)
        || caps.contains(&ManageAllSchedules)
    {
        result.extend(["list_schedules", "modify_schedule", "delete_schedule"]);
    }
    if root {
        result.extend([
            "revoke",
            "restore",
            "directory_remove",
            "list_runs",
            "cancel_run",
        ]);
    }
    result
}

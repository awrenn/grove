//! Generated functional scenarios. The oracle uses a FIFO and logical run
//! numbers only. It never asks the controller or Verus decision code what to expect.
use super::*;
use agent_operator::{lifecycle::Effect, store::Session};
use anyhow::ensure;
use proptest::prelude::*;
use std::collections::VecDeque;

#[derive(Debug, Clone, Copy)]
enum Step {
    Submit,
    Revisit(usize),
    Suspend(bool),
    Limit(Option<u32>),
    Claim(bool, bool),
    FailInfra,
    Finish(Outcome),
    Clean,
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        5 => Just(Step::Submit),
        3 => (0usize..8).prop_map(Step::Revisit),
        2 => any::<bool>().prop_map(Step::Suspend),
        2 => prop::option::of(0u32..4).prop_map(Step::Limit),
        3 => Just(Step::Claim(true,true)),
        1 => (any::<bool>(),any::<bool>()).prop_map(|(a,b)|Step::Claim(a,b)),
        2 => Just(Step::FailInfra),
        3 => prop::sample::select(vec![Outcome::Failed,Outcome::Succeeded,Outcome::Lost,Outcome::Cancelled]).prop_map(Step::Finish),
        3 => Just(Step::Clean),
    ]
}

#[derive(Default)]
struct Model {
    pending: VecDeque<usize>,
    rejected: Vec<usize>,
    active: Option<(usize, Phase)>,
    done: Vec<(usize, Outcome)>,
    limit: Option<u32>,
    suspended: bool,
}

impl Model {
    fn reconcile(&mut self, n: usize) -> &'static str {
        if self.rejected.contains(&n) {
            return "Rejected";
        }
        let queued = self.pending.contains(&n);
        if !self.suspended
            && self.active.is_none()
            && self.pending.front().is_none_or(|head| *head == n)
        {
            self.pending.pop_front();
            self.active = Some((n, Phase::Provisioning));
            return "Provisioning";
        }
        if !queued {
            if self
                .limit
                .is_some_and(|max| self.pending.len() >= max as usize)
            {
                self.rejected.push(n);
                return "Rejected";
            }
            self.pending.push_back(n);
        }
        if self.suspended {
            "Suspended"
        } else {
            "Queued"
        }
    }
}

async fn lifecycle(steps: &[Step]) -> Result<()> {
    let (app, _, _) = fixture().await;
    let mut a = app
        .create_agent(
            "subject",
            Definition {
                instructions: "test".into(),
                ..Definition::default()
            },
            &app.root,
            &app.root,
        )
        .await?;
    let id = a.id();
    let mut runs = Vec::<AgentRun>::new();
    let mut workers = reconcile::Workers::new();
    let mut model = Model::default();
    for (index, step) in steps.iter().copied().enumerate() {
        match step {
            Step::Submit | Step::Revisit(_) => {
                let n = if let Step::Revisit(i) = step {
                    // Re-deliver the original pre-status event for a waiting or rejected UID.
                    let count = model.pending.len() + model.rejected.len();
                    if count == 0 {
                        continue;
                    }
                    *model
                        .pending
                        .iter()
                        .chain(&model.rejected)
                        .nth(i % count)
                        .unwrap()
                } else {
                    let n = runs.len();
                    let spec = AgentRunSpec::new(Invocation::named(id.clone(), "test".into()));
                    let run = app.create_run(&format!("job-{n}"), spec).await?;
                    // Reserve the worker slot before reconciliation. No sandbox can start.
                    workers.insert(run.uid().unwrap(), tokio::spawn(async { 0 }));
                    runs.push(run);
                    n
                };
                let expected = model.reconcile(n);
                a.spec.suspended = model.suspended;
                a.spec.max_queue_depth = model.limit;
                app.run(&runs[n], std::slice::from_ref(&a), &mut workers, &[])
                    .await?;
                let status = app.runs.get(&runs[n].name_any()).await?.status.unwrap();
                ensure!(
                    status.phase == expected,
                    "step {index}, run {n}: expected {expected}, got {status:?}"
                );
                if expected == "Rejected" {
                    ensure!(status.reason.as_deref() == Some("QueueFull"));
                }
            }
            Step::Limit(limit) => model.limit = limit,
            Step::Suspend(value) => model.suspended = value,
            _ => {
                let Some((n, phase)) = model.active else {
                    continue;
                };
                let uid = runs[n].uid().unwrap();
                let mut db = app.db.lock().await;
                let (observed, expected) = match step {
                    Step::Claim(pod, ready) => {
                        let launch = pod && ready && phase == Phase::Provisioning;
                        if launch {
                            model.active = Some((n, Phase::Running));
                        }
                        (
                            db.claim(&uid, pod, ready, |_| Ok(()))?,
                            if launch { Effect::Launch } else { Effect::None },
                        )
                    }
                    Step::FailInfra => {
                        let effect = match phase {
                            Phase::Provisioning => Effect::RetryProvision,
                            Phase::Cleaning(_) => Effect::Cleanup,
                            _ => Effect::None,
                        };
                        (db.observe(&uid, Event::InfrastructureFailure)?, effect)
                    }
                    Step::Finish(result) => {
                        let effect = match result {
                            Outcome::Cancelled => db.cancel(
                                Session {
                                    agent: &app.root,
                                    run: "root",
                                },
                                &uid,
                            )?,
                            Outcome::Failed => db.observe(&uid, Event::ModelFailed)?,
                            Outcome::Succeeded => db.observe(&uid, Event::ModelSucceeded)?,
                            Outcome::Lost => db.observe(&uid, Event::ConfirmedLoss)?,
                        };
                        if phase == Phase::Running
                            || (phase == Phase::Provisioning && result == Outcome::Cancelled)
                        {
                            model.active = Some((n, Phase::Cleaning(result)));
                            (effect, Effect::Cleanup)
                        } else {
                            (effect, Effect::None)
                        }
                    }
                    Step::Clean => {
                        if let Phase::Cleaning(result) = phase {
                            model.active = None;
                            model.done.push((n, result));
                        }
                        (db.observe(&uid, Event::Cleaned)?, Effect::None)
                    }
                    _ => unreachable!(),
                };
                ensure!(
                    observed == expected,
                    "step {index}: expected {expected:?}, got {observed:?}"
                );
            }
        }
        let db = app.db.lock().await;
        let queue = db
            .connection()
            .prepare("SELECT run FROM waiting WHERE agent=? ORDER BY seq")?
            .query_map([&id], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ensure!(
            queue
                == model
                    .pending
                    .iter()
                    .map(|n| runs[*n].uid().unwrap())
                    .collect::<Vec<_>>(),
            "FIFO diverged at step {index}"
        );
        let count = |sql| {
            db.connection()
                .query_row(sql, [&id], |r| r.get::<_, usize>(0))
        };
        ensure!(
            count("SELECT count(*) FROM runs WHERE agent=?")?
                == model.done.len() + usize::from(model.active.is_some())
        );
        ensure!(
            count("SELECT count(*) FROM queue_rejections WHERE agent=?")? == model.rejected.len()
        );
        for (n, phase) in model
            .active
            .into_iter()
            .chain(model.done.iter().map(|&(n, out)| (n, Phase::Done(out))))
        {
            ensure!(
                db.phase(&runs[n].uid().unwrap())? == phase,
                "phase diverged at step {index} for run {n}"
            );
        }
        ensure!(db.phase("root")? == Phase::Running && queue::depth(&db, &app.root)? == 0);
    }
    Ok(())
}

fn run(f: impl std::future::Future<Output = Result<()>>) -> Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(f)
}

// Keep the ordinary controller suite quick. Respect explicit exploration budgets.
fn config() -> ProptestConfig {
    let mut options = ProptestConfig::default();
    if std::env::var_os("PROPTEST_CASES").is_none() {
        options.cases = 32;
    }
    options
}

proptest! {
    #![proptest_config(config())]
    #[test]
    fn lifecycle_traces(steps in prop::collection::vec(step(), 1..40)) {
        run(lifecycle(&steps)).unwrap();
    }
}

// Exercise the actual JSON router and SQLite receipts. The model records only
// messages returned by sends, never derives expected state from a list response.
async fn post(
    router: &axum::Router,
    token: &str,
    body: &Value,
) -> Result<axum::response::Response> {
    use tower::ServiceExt;
    let request = Request::post("/v1/call")
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))?;
    Ok(router.clone().oneshot(request).await?)
}

async fn call(router: &axum::Router, token: &str, body: Value) -> Result<Value> {
    let response = post(router, token, &body).await?;
    let status = response.status();
    ensure!(status.is_success(), "{body} returned {status}");
    Ok(serde_json::from_slice(
        &to_bytes(response.into_body(), 1024 * 1024).await?,
    )?)
}

#[derive(Clone, Debug)]
enum Mail {
    Send,
    Reply,
    Read,
    Thread,
    Search,
}

struct Letter {
    id: i64,
    thread: i64,
    recipient: usize,
    body: String,
    unread: bool,
    hops: u8,
}

async fn mailbox(steps: &[(bool, Mail, usize)]) -> Result<()> {
    let (app, _, root) = fixture().await;
    let peer = app
        .create_agent(
            "peer",
            Definition {
                instructions: "test".into(),
                capabilities: vec!["message.send".into()],
                ..Definition::default()
            },
            &app.root,
            &app.root,
        )
        .await?;
    let tokens = [root, login(&mut *app.db.lock().await, &peer, "peer-run")];
    let agents = [app.root.clone(), peer.id()];
    let router = api::router(app);
    let mut budgets = [4u8; 2]; // Both fixture sessions start with four hops.
    let mut letters = Vec::<Letter>::new();
    for (index, (side, op, choice)) in steps.iter().enumerate() {
        let actor = usize::from(*side);
        let token = &tokens[actor];
        let selected = choice % letters.len().max(1);
        let body = format!("entry/{index}/🌿");
        let op = if letters.is_empty() { &Mail::Send } else { op };
        match op {
            Mail::Send | Mail::Reply => {
                let parent = matches!(op, Mail::Reply).then(|| &letters[selected]);
                let req = if let Some(msg) = parent {
                    json!({"action":"reply","message":msg.id,"body":body})
                } else {
                    json!({"action":"send_message","target":agents[1-actor],"subject":"sample","body":body})
                };
                let budget = parent.map_or(budgets[actor], |msg| budgets[actor].min(msg.hops));
                if let Some(hops) = budget.checked_sub(1) {
                    let id = call(&router, token, req).await?["id"].as_i64().unwrap();
                    ensure!(letters.last().is_none_or(|l| l.id < id));
                    letters.push(Letter {
                        id,
                        thread: parent.map_or(id, |msg| msg.thread),
                        hops,
                        recipient: 1 - actor,
                        body,
                        unread: true,
                    });
                } else {
                    let failed = post(&router, token, &req).await?;
                    ensure!(
                        failed.status() == axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                        "expected hop exhaustion at step {index}, got {}",
                        failed.status()
                    );
                    let diagnostic: Value =
                        serde_json::from_slice(&to_bytes(failed.into_body(), 1024).await?)?;
                    let expected = if budgets[actor] == 0 {
                        "run_hops_exhausted"
                    } else {
                        "message_hops_exhausted"
                    };
                    ensure!(
                        diagnostic["diagnostic"] == expected,
                        "step {index}: {diagnostic}"
                    );
                    ensure!(diagnostic["message"]
                        .as_str()
                        .is_some_and(|m| m.contains("Do not retry")));
                }
            }
            Mail::Read => {
                let msg = &mut letters[selected];
                let result = call(
                    &router,
                    token,
                    json!({"action":"read_message","message":msg.id}),
                )
                .await?;
                ensure!(result["body"] == msg.body);
                if msg.recipient == actor && msg.unread {
                    budgets[actor] = budgets[actor].min(msg.hops);
                    msg.unread = false;
                }
            }
            Mail::Thread => {
                let thread = letters[selected].thread;
                let after = if choice % 2 == 0 {
                    0
                } else {
                    letters[selected].id
                };
                let page = call(
                    &router,
                    token,
                    json!({"action":"read_thread","message":thread,"after":after}),
                )
                .await?;
                let expected = letters
                    .iter_mut()
                    .filter(|l| l.thread == thread && l.id > after)
                    .take(50)
                    .collect::<Vec<_>>();
                let rows = page["messages"].as_array().unwrap();
                ensure!(rows.len() == expected.len());
                for (row, msg) in rows.iter().zip(expected) {
                    ensure!(row[0]["id"] == msg.id && row[1] == msg.body);
                    if msg.recipient == actor && msg.unread {
                        budgets[actor] = budgets[actor].min(msg.hops);
                        msg.unread = false;
                    }
                }
            }
            Mail::Search => {
                let msg = &letters[selected];
                let results = call(
                    &router,
                    token,
                    json!({"action":"search_messages","search":msg.body}),
                )
                .await?;
                let hits = results["messages"].as_array().unwrap();
                ensure!(hits.len() == 1 && hits[0]["id"] == msg.id);
            }
        }
        for (i, t) in tokens.iter().enumerate() {
            let unread = letters
                .iter()
                .filter(|l| l.unread && l.recipient == i)
                .collect::<Vec<_>>();
            let result = call(&router, t, json!({"action":"list_unread"})).await?;
            let rows = result["messages"].as_array().unwrap();
            ensure!(
                rows.len() == unread.len().min(50),
                "unread count at step {index}, side {i}"
            );
            for (row, msg) in rows.iter().zip(&unread) {
                ensure!(
                    row["id"] == msg.id
                        && row["thread"] == msg.thread
                        && row["destination"] == agents[i]
                        && row["source"] == agents[1 - i]
                        && row["remaining_hops"] == msg.hops
                        && row["unread"] == true
                );
            }
            ensure!(
                call(&router, t, json!({"action":"get_self"})).await?["pending"] == unread.len()
            );
        }
    }
    Ok(())
}

fn mail_step() -> impl Strategy<Value = (bool, Mail, usize)> {
    let operation = prop::sample::select(vec![
        Mail::Send,
        Mail::Reply,
        Mail::Read,
        Mail::Thread,
        Mail::Search,
    ]);
    (any::<bool>(), operation, 0usize..24)
}

proptest! {
    #![proptest_config(config())]
    #[test]
    fn mailbox_traces(steps in prop::collection::vec(mail_step(), 1..24)) {
        run(mailbox(&steps)).unwrap();
    }
}

#[test]
fn thread_receipts_stop_at_the_page_boundary() -> Result<()> {
    use Mail::*;
    let mut steps = vec![(false, Send, 0)];
    steps.extend(vec![(false, Reply, 0); 50]);
    // The first read covers IDs 1 through 50. Repeating it leaves ID 51 unread.
    steps.extend([(true, Thread, 0), (true, Thread, 0), (true, Thread, 49)]);
    run(mailbox(&steps))
}

#[test]
fn reading_the_last_hop_affects_new_threads() -> Result<()> {
    use Mail::*;
    run(mailbox(&[
        (false, Send, 0),
        (true, Reply, 0),
        (false, Reply, 1),
        (true, Reply, 2),
        // The reply is exhausted, but the run still has hops until it reads the message.
        (false, Reply, 3),
        (false, Send, 0),
        (false, Read, 3),
        (false, Send, 0),
        (true, Send, 0),
    ]))
}

#[test]
fn cleanup_before_releasing_a_suspended_backlog() -> Result<()> {
    use Step::*;
    run(lifecycle(&[
        Submit,
        Claim(true, true),
        Suspend(true),
        Limit(Some(2)),
        Submit,
        Submit,
        Submit,
        Finish(Outcome::Lost),
        FailInfra,
        Limit(Some(0)),
        Suspend(false),
        Revisit(0),
        Clean,
        Revisit(1),
        Revisit(0),
        Claim(true, true),
        Claim(true, true),
        Finish(Outcome::Succeeded),
        Clean,
        Revisit(0),
        Revisit(0),
    ]))
}

#[tokio::test]
async fn unrelated_mail_denial_stays_private() -> Result<()> {
    let (app, _, token) = fixture().await;
    let result = post(
        &api::router(app),
        &token,
        &json!({"action":"reply","message":123,"body":"test"}),
    )
    .await?;
    ensure!(result.status() == axum::http::StatusCode::FORBIDDEN);
    ensure!(to_bytes(result.into_body(), 1024).await?.is_empty());
    Ok(())
}

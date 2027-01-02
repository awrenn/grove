use agent_operator::{
    authority::{
        can_delegate,
        Cap::{self, *},
    },
    lifecycle::{Effect, Event::*, Outcome, Phase},
    profiles::resolve,
    store::{Error, Outgoing::*, Policy, Session, Store},
};

const ROOT: Session = Session {
    agent: "shepherd",
    run: "root-run",
};
const A: Session = Session {
    agent: "coordinator",
    run: "a1",
};
const B: Session = Session {
    agent: "analyst",
    run: "b1",
};
const C: Session = Session {
    agent: "monitor",
    run: "c1",
};

fn policy<'a>(agent: &'a str, caps: &'a [Cap]) -> Policy<'a> {
    Policy {
        agent,
        caps,
        suspended: false,
    }
}
fn messaging(s: Session<'_>) -> Policy<'_> {
    policy(s.agent, &[MessageSend])
}
fn launch(db: &mut Store, s: Session<'_>) {
    db.admit(s.run, messaging(s), 4).unwrap();
    assert_eq!(
        db.claim(s.run, true, true, |_| Ok(())).unwrap(),
        Effect::Launch
    );
}
fn fixture() -> Store {
    let mut db = Store::open(":memory:", ROOT.agent).unwrap();
    for s in [ROOT, A, B, C] {
        launch(&mut db, s);
    }
    db
}

#[test]
fn union_revocation_and_attenuation() {
    let p = resolve(
        &[
            MessageSend,
            MessageSend,
            Delegate(3),
            ScheduleAgents,
            ManageAgents,
            Extension(0, true),
            Extension(0, true),
            Extension(1, true),
            Extension(2, false),
        ],
        &[Extension(1, true)],
    )
    .unwrap();
    assert!(!p.contains(&Extension(1, true)));
    assert_eq!(p.iter().filter(|&&c| c == Extension(0, true)).count(), 1);
    assert!(can_delegate(&p, &[Extension(0, true), Delegate(2)]));
    assert!(can_delegate(&p, &[]));
    assert!(!can_delegate(&[Extension(0, true)], &[]));
    for cap in [MemoryReadDescendants, MemoryCloneDescendants] {
        assert!(can_delegate(&[Delegate(3), cap], &[cap]));
        assert!(!can_delegate(&[Delegate(3)], &[cap]));
    }
    for denied in [
        Extension(1, true),
        Delegate(0),
        Delegate(3),
        Delegate(4),
        Extension(2, false),
        ScheduleAgents,
        ManageAgents,
    ] {
        assert!(!can_delegate(&p, &[Extension(0, true), denied]));
    }
    for privileged in [
        Extension(3, false),
        ScheduleSelf,
        ManageAllAgents,
        ManageAllSchedules,
    ] {
        assert!(!can_delegate(&[Delegate(3), privileged], &[privileged]));
    }
    assert!(resolve(&[Delegate(0)], &[]).is_err());
}

#[test]
fn check_grants_before_admitting_run() {
    let mut db = fixture();
    let p = policy(A.agent, &[Delegate(2), Extension(0, true)]);
    let target = policy(B.agent, &[Extension(0, true), Delegate(1)]);
    assert!(db.delegate(C, p, "new", target).is_err());
    assert!(db
        .delegate(
            A,
            p,
            "new",
            Policy {
                suspended: true,
                ..target
            }
        )
        .is_err());
    assert!(db
        .delegate(A, p, "new", policy(B.agent, &[Extension(1, true)]))
        .is_err());
    db.delegate(A, p, "new", target).unwrap();
    assert_eq!(db.phase("new").unwrap(), Phase::Provisioning);
}

#[test]
fn competing_controllers_and_restart_cannot_reissue_launch() {
    let path = std::env::temp_dir().join(format!(
        "agent-run-{}-{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::File::create_new(&path).unwrap();
    let mut db = Store::open(&path, ROOT.agent).unwrap();
    db.admit(A.run, messaging(A), 5).unwrap();
    assert_eq!(
        db.observe(A.run, InfrastructureFailure).unwrap(),
        Effect::RetryProvision
    );
    drop(db);
    let gate = std::sync::Barrier::new(2);
    let effects = std::thread::scope(|scope| {
        let workers = [0, 1].map(|_| {
            scope.spawn(|| {
                let db = Store::open(&path, ROOT.agent).unwrap();
                gate.wait();
                db.claim(A.run, true, true, |_| Ok(())).unwrap()
            })
        });
        workers.map(|w| w.join().unwrap())
    });
    assert!(effects.contains(&Effect::Launch) && effects.contains(&Effect::None));
    let mut db = Store::open(&path, ROOT.agent).unwrap();
    assert!(db.admit(A.run, messaging(A), 4).is_err());
    assert_eq!(
        db.claim(A.run, true, true, |_| Ok(())).unwrap(),
        Effect::None
    );
    assert_eq!(
        db.observe(A.run, InfrastructureFailure).unwrap(),
        Effect::None
    );
    assert_eq!(db.observe(A.run, ModelFailed).unwrap(), Effect::Cleanup);
    assert_eq!(
        db.observe(A.run, InfrastructureFailure).unwrap(),
        Effect::Cleanup
    );
    db.observe(A.run, Cleaned).unwrap();
    assert_eq!(
        db.claim(A.run, true, true, |_| Ok(())).unwrap(),
        Effect::None
    );
    for e in [ModelSucceeded, InfrastructureFailure] {
        assert_eq!(db.observe(A.run, e).unwrap(), Effect::None);
    }
    assert_eq!(db.phase(A.run).unwrap(), Phase::Done(Outcome::Failed));
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn cancellation_requires_live_root() {
    let mut db = fixture();
    assert!(db.observe(B.run, Cancel).is_err());
    assert!(db.cancel(A, B.run).is_err());
    assert!(db
        .cancel(
            Session {
                agent: ROOT.agent,
                run: A.run
            },
            B.run
        )
        .is_err());
    assert_eq!(db.cancel(ROOT, B.run).unwrap(), Effect::Cleanup);
    assert!(db.list(B, 0, true, "").is_err());
    db.observe(B.run, Cleaned).unwrap();
    assert_eq!(db.phase(B.run).unwrap(), Phase::Done(Outcome::Cancelled));
    db.observe(ROOT.run, ModelSucceeded).unwrap();
    assert!(db.cancel(ROOT, A.run).is_err());
}

#[test]
fn private_fifo_survives_runtime_and_ack_is_scoped() {
    let mut db = fixture();
    let send = || Start {
        destination: B.agent,
        subject: "budget",
    };
    assert!(db.send(A, policy(A.agent, &[]), send(), "").is_err());
    let first = db.send(A, messaging(A), send(), "one").unwrap();
    let second = db.send(A, messaging(A), send(), "two").unwrap();
    assert_eq!(db.read(A, first).unwrap(), "one");
    assert!(db.read(C, first).is_err());
    assert!(db.list(C, 0, false, "one").unwrap().is_empty());
    assert!(db
        .send(C, messaging(C), Reply { message: first }, "join")
        .is_err());
    assert!(db
        .read(
            Session {
                agent: B.agent,
                run: C.run
            },
            first
        )
        .is_err());
    let rows = db.list(B, 0, true, "").unwrap();
    assert_eq!(
        rows.iter().map(|r| r.id).collect::<Vec<_>>(),
        [first, second]
    );
    assert_eq!(db.read(B, first).unwrap(), "one");
    db.observe(B.run, ModelFailed).unwrap();
    assert!(db.read(B, second).is_err());
    let next = Session { run: "b2", ..B };
    launch(&mut db, next);
    assert_eq!(db.list(next, 0, true, "").unwrap()[0].id, second);
    assert_eq!(db.list(next, 0, false, "one").unwrap()[0].id, first);
    assert_eq!(db.read(next, first).unwrap(), "one");
    let reply = db
        .send(next, messaging(next), Reply { message: first }, "ok")
        .unwrap();
    let rows = db.list(A, 0, true, "").unwrap();
    assert_eq!((rows[0].id, rows[0].thread), (reply, first));
}

#[test]
fn reply_budget_cannot_be_reset_by_a_different_sender() {
    let mut db = fixture();
    let mut id = db
        .send(
            A,
            messaging(A),
            Start {
                destination: B.agent,
                subject: "test",
            },
            "start",
        )
        .unwrap();
    for s in [B, A, B] {
        id = db
            .send(s, messaging(s), Reply { message: id }, "ok")
            .unwrap();
    }
    assert!(matches!(
        db.send(A, messaging(A), Reply { message: id }, "again"),
        Err(Error::Exhausted)
    ));
}

#[test]
fn thread_reads_acknowledge_only_incoming_page() {
    let mut db = fixture();
    let root = db
        .send(
            A,
            messaging(A),
            Start {
                destination: B.agent,
                subject: "one",
            },
            "start",
        )
        .unwrap();
    for _ in 0..50 {
        db.send(A, messaging(A), Reply { message: root }, "more")
            .unwrap();
    }
    let other = db
        .send(
            B,
            messaging(B),
            Start {
                destination: A.agent,
                subject: "two",
            },
            "second",
        )
        .unwrap();
    assert!(db.threads(C, None).unwrap().is_empty());
    assert!(db.read_thread(C, root, 0).unwrap().is_empty());
    let threads = db.threads(B, None).unwrap();
    assert_eq!((threads[0].id, threads[1].unread), (other, 51));
    assert_eq!(db.threads(B, Some(other)).unwrap().len(), 1);
    let page = db.read_thread(B, root, 0).unwrap();
    assert_eq!(page.len(), 50);
    assert_eq!(db.threads(B, None).unwrap()[1].unread, 1);
    let rest = db.read_thread(B, root, page.last().unwrap().0.id).unwrap();
    assert_eq!(rest.len(), 1);
    assert_eq!(db.threads(B, None).unwrap()[1].unread, 0);
    db.read_thread(B, other, 0).unwrap();
    assert_eq!(db.threads(A, None).unwrap()[0].unread, 1);
}

#[test]
fn reading_last_hop_cannot_reset_budget_with_new_thread() {
    let mut db = Store::open(":memory:", ROOT.agent).unwrap();
    db.admit(A.run, messaging(A), 1).unwrap();
    db.claim(A.run, true, true, |_| Ok(())).unwrap();
    launch(&mut db, B);
    let m = db
        .send(
            A,
            messaging(A),
            Start {
                destination: B.agent,
                subject: "last",
            },
            "end",
        )
        .unwrap();
    db.read(B, m).unwrap();
    assert!(matches!(
        db.send(
            B,
            messaging(B),
            Start {
                destination: A.agent,
                subject: "new"
            },
            "again"
        ),
        Err(Error::Exhausted)
    ));
}

#[test]
fn human_reply_scope_and_history() {
    let mut db = fixture();
    let id = db.human_send("human:alice", A.agent, "hello").unwrap();
    let restricted = policy(A.agent, &[]);
    assert!(db
        .send(B, policy(B.agent, &[]), Reply { message: id }, "no")
        .is_err());
    let peer = db
        .send(
            B,
            messaging(B),
            Start {
                destination: A.agent,
                subject: "agent",
            },
            "hi",
        )
        .unwrap();
    assert!(db
        .send(A, restricted, Reply { message: peer }, "no")
        .is_err());
    assert!(db
        .send(
            A,
            restricted,
            Start {
                destination: "human:alice",
                subject: "hi"
            },
            "no"
        )
        .is_err());
    assert_eq!(db.read(A, id).unwrap(), "hello");
    let reply = db
        .send(A, restricted, Reply { message: id }, "answer")
        .unwrap();
    assert!(db
        .send(A, restricted, Reply { message: reply }, "no")
        .is_err());
    assert!(db.conversation("human:bob", A.agent, 0).unwrap().is_empty());
    assert!(db
        .conversation("human:alice", B.agent, 0)
        .unwrap()
        .is_empty());
    let page = db.conversation("human:alice", A.agent, id).unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].0.thread, id);
    assert!(page[0].0.unread);
    assert!(
        !db.conversation("human:alice", A.agent, id).unwrap()[0]
            .0
            .unread
    );
}
#[test]
fn reopen_thread_with_receipts() {
    let path = std::env::temp_dir().join(format!("agent-mailbox-{}.db", std::process::id()));
    let store = Store::open(&path, ROOT.agent).unwrap();
    let c = store.connection();
    c.execute_batch("INSERT INTO runs VALUES('a1','coordinator',NULL,'running',4),('b1','analyst',NULL,'running',4);
    INSERT INTO messages VALUES(1,'coordinator','a1','analyst',NULL,NULL,'topic','one',3,101),(2,'analyst','b1','coordinator',1,1,'topic','two',2,102);
    INSERT INTO receipts VALUES(1,'b1',103);").unwrap();
    drop(store);
    for _ in 0..2 {
        let mut db = Store::open(&path, ROOT.agent).unwrap();
        assert!(db.list(B, 0, true, "").unwrap().is_empty());
        assert_eq!(db.read_thread(A, 1, 0).unwrap()[1].1, "two");
        db.human_send("human:alice", A.agent, "hi").unwrap();
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn launch_requires_both_observations_and_a_committed_claim() {
    let mut db = Store::open(":memory:", ROOT.agent).unwrap();
    db.admit(A.run, messaging(A), 4).unwrap();
    assert!(db.observe(A.run, Claim(true, true)).is_err());
    for (pod, process) in [(false, false), (true, false), (false, true)] {
        assert_eq!(
            db.claim(A.run, pod, process, |_| panic!("premature handoff"))
                .unwrap(),
            Effect::None
        );
        assert_eq!(db.phase(A.run).unwrap(), Phase::Provisioning);
    }
    db.connection()
        .execute("CREATE TABLE claims(run TEXT)", [])
        .unwrap();
    assert!(db
        .claim(A.run, true, true, |tx| {
            tx.execute("INSERT INTO claims VALUES(?)", [A.run])?;
            Err(Error::Denied)
        })
        .is_err());
    assert_eq!(
        db.connection()
            .query_row("SELECT count(*) FROM claims", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(db.phase(A.run).unwrap(), Phase::Provisioning);
}

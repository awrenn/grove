//! Local deterministic event trace. No external services or agent execution.
use agent_operator::{
    authority::Cap,
    lifecycle::Event::*,
    profiles::resolve,
    store::{Error, Outgoing, Policy, Session, Store},
};

fn main() -> Result<(), Error> {
    let mut db = Store::open(":memory:", "shepherd")?;
    let coordinator = Session {
        agent: "coordinator",
        run: "manual-1",
    };
    let analyst = Session {
        agent: "analyst",
        run: "delegated-1",
    };
    let caps = resolve(
        &[
            Cap::Delegate(3),
            Cap::MessageSend,
            Cap::ScheduleAgents,
            Cap::ManageAgents,
            Cap::Extension(0, true),
        ],
        &[],
    )
    .unwrap();
    let parent = Policy {
        agent: coordinator.agent,
        caps: &caps,
        suspended: false,
    };
    let child = Policy {
        agent: analyst.agent,
        caps: &[Cap::Extension(0, true), Cap::MessageSend],
        suspended: false,
    };
    db.admit(coordinator.run, parent, 4)?;
    db.claim(coordinator.run, true, true, |_| Ok(()))?;
    db.delegate(coordinator, parent, analyst.run, child)?;
    db.observe(analyst.run, InfrastructureFailure)?;
    for started in [false, true, true] {
        println!(
            "claim -> {:?}",
            db.claim(analyst.run, started, true, |_| Ok(()))?
        );
    }
    let id = db.send(
        analyst,
        child,
        Outgoing::Start {
            destination: coordinator.agent,
            subject: "Report",
        },
        "Example result",
    )?;
    for event in [ModelSucceeded, Cleaned] {
        let effect = db.observe(analyst.run, event)?;
        println!("{event:?} -> {effect:?} ({:?})", db.phase(analyst.run)?);
    }
    println!(
        "Coordinator read {:?}, {} unread",
        db.read(coordinator, id)?,
        db.list(coordinator, 0, true, "")?.len()
    );
    Ok(())
}

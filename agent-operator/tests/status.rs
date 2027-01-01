use agent_operator::{
    lifecycle::Outcome::{Failed, Succeeded},
    status::{observe, Instance, Invocation, Mode, Progress::*, Receipt, Runtime::*},
};

const FIRST: Instance = Instance {
    sandbox: 1,
    process: 2,
};
const SECOND: Instance = Instance {
    process: 3,
    ..FIRST
};
const RUN: Invocation = Invocation {
    agent: 4,
    run: 5,
    instance: FIRST,
    mode: Mode::Persistent,
};
const RECEIPT: Receipt = Receipt {
    agent: RUN.agent,
    run: RUN.run,
    instance: FIRST,
    outcome: Succeeded,
};

#[test]
fn healthy_runtime_can_host_both_failed_and_successful_work() {
    let failed = Receipt {
        outcome: Failed,
        ..RECEIPT
    };
    assert_eq!(
        observe(RUN, InFlight, Ready(FIRST), Some(failed)),
        Finished(Failed)
    );
    let next = Invocation { run: 6, ..RUN };
    assert_eq!(
        observe(next, InFlight, Ready(FIRST), Some(failed)),
        InFlight
    );
    let success = Receipt {
        run: next.run,
        ..RECEIPT
    };
    assert_eq!(
        observe(next, InFlight, Ready(FIRST), Some(success)),
        Finished(Succeeded)
    );
}

#[test]
fn only_original_receipt_resolves_an_interrupted_turn() {
    assert_eq!(observe(RUN, InFlight, Unobserved, None), InFlight);
    for loss in [Lost(FIRST), Exited(FIRST, 0), Exited(FIRST, 137)] {
        let pending = observe(RUN, InFlight, loss, None);
        assert_eq!(pending, Unknown);
        for wrong in [
            Receipt {
                agent: 9,
                ..RECEIPT
            },
            Receipt { run: 9, ..RECEIPT },
            Receipt {
                instance: SECOND,
                ..RECEIPT
            },
            Receipt {
                instance: Instance {
                    sandbox: 9,
                    ..FIRST
                },
                ..RECEIPT
            },
        ] {
            assert_eq!(observe(RUN, pending, Ready(SECOND), Some(wrong)), Unknown);
        }
        let done = observe(RUN, pending, Ready(SECOND), Some(RECEIPT));
        assert_eq!(done, Finished(Succeeded));
        let conflict = Receipt {
            outcome: Failed,
            ..RECEIPT
        };
        assert_eq!(observe(RUN, done, loss, Some(conflict)), done);
    }
}

#[test]
fn one_shot_requires_the_bound_process_result() {
    let task = Invocation {
        mode: Mode::OnDemand,
        ..RUN
    };
    assert_eq!(
        observe(task, InFlight, Exited(SECOND, 0), Some(RECEIPT)),
        InFlight
    );
    let missing = observe(task, InFlight, Lost(FIRST), Some(RECEIPT));
    assert_eq!(missing, Unknown);
    assert_eq!(
        observe(task, missing, Exited(FIRST, 0), None),
        Finished(Succeeded)
    );
    for code in [1, 17, 137] {
        let failure = observe(task, InFlight, Exited(FIRST, code), Some(RECEIPT));
        assert_eq!(failure, Finished(Failed));
        assert_eq!(observe(task, failure, Exited(FIRST, 0), None), failure);
    }
}

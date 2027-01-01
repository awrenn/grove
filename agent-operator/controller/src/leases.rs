//! Demand snapshots keyed by immutable Agent UID. Store deadlines rather than
//! periodically ticking inactive agents. Reconciliation owns the expiry timer.
use agent_operator::coordination::demanded;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Deadlines {
    pub idle_seconds: Option<u32>,
    pub active: i64,
    pub warm: i64,
}
impl Deadlines {
    fn next(self, at: i64) -> Option<i64> {
        [self.active, self.warm]
            .into_iter()
            .filter(|d| *d > at)
            .min()
    }
}
#[derive(Clone, Default)]
pub(crate) struct Leases(Arc<Mutex<HashMap<String, Deadlines>>>);
impl Leases {
    pub(crate) fn update(&self, uid: &str, value: Deadlines) -> bool {
        let old = self.0.lock().unwrap().insert(uid.into(), value);
        // An already armed timer will observe an extension. Earlier expiry,
        // a newly active holder or a recovered registration needs attention now.
        match old {
            Some(old) if old == value => false,
            Some(old)
                if old.idle_seconds == value.idle_seconds
                    && old.active > crate::reconcile::now()
                    && value.active >= old.active
                    && value.warm >= old.warm =>
            {
                false
            }
            _ => true,
        }
    }
    pub(crate) fn remove(&self, uid: &str) -> bool {
        self.0.lock().unwrap().remove(uid).is_some()
    }
    pub(crate) fn matches_registration(
        &self,
        uid: &str,
        eligible: bool,
        idle: Option<u32>,
    ) -> bool {
        self.0.lock().unwrap().get(uid).map(|d| d.idle_seconds) == eligible.then_some(idle)
    }
    #[cfg(test)]
    pub(crate) fn enrolled(&self, uid: &str) -> bool {
        self.0.lock().unwrap().contains_key(uid)
    }
    pub(crate) fn uids(&self) -> std::collections::HashSet<String> {
        self.0.lock().unwrap().keys().cloned().collect()
    }
    pub(crate) fn deadline(&self, uid: &str, at: i64) -> Option<i64> {
        self.0.lock().unwrap().get(uid)?.next(at)
    }
    pub(crate) fn demanded(&self, uid: &str, queued: bool) -> bool {
        self.0
            .lock()
            .unwrap()
            .get(uid)
            .is_some_and(|d| demanded(d.active, d.warm, crate::reconcile::now(), queued))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn renewal_extends_the_timer_without_requeuing_the_agent() {
        let leases = Leases::default();
        let now = crate::reconcile::now();
        let at = |n| Deadlines {
            idle_seconds: None,
            active: now + n,
            warm: now + n + 30,
        };
        assert!(leases.update("a", at(60)));
        assert!(!leases.update("a", at(80)));
        assert_eq!(leases.deadline("a", now + 60), Some(now + 80));
        assert!(leases.update("a", at(65)));
        assert!(leases.update(
            "a",
            Deadlines {
                idle_seconds: None,
                active: 0,
                warm: now + 30
            }
        ));
        assert!(leases.update("a", at(60)));
    }
    #[test]
    fn only_future_transitions_need_timers() {
        let leases = Leases::default();
        leases.update(
            "a",
            Deadlines {
                idle_seconds: None,
                active: 60,
                warm: 80,
            },
        );
        assert_eq!(leases.deadline("a", 59), Some(60));
        assert_eq!(leases.deadline("a", 60), Some(80));
        assert_eq!(leases.deadline("a", 80), None);
        assert!(leases.enrolled("a"));
        assert!(leases.remove("a"));
        assert_eq!(leases.deadline("a", 20), None);
    }
}

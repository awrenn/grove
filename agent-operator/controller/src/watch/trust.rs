//! Keep trust I/O off the reconciliation loop. Coalesce by UID, including
//! changes arriving while an earlier publication is still in flight.
use super::*;
use futures_util::stream::FuturesUnordered;
use std::collections::BTreeSet;

#[derive(Default)]
pub(super) struct Queue {
    pending: Mutex<BTreeSet<String>>,
    changed: Notify,
}
impl Queue {
    pub(super) fn queue(&self, uid: &str) {
        if self.pending.lock().unwrap().insert(uid.to_owned()) {
            self.changed.notify_one();
        }
    }
}
async fn publish(app: &App, uid: String) -> (String, Option<i64>) {
    let due = if let Some(agent) = app.inventory.agent(&uid) {
        match crate::human::trust::sync(app, &agent).await {
            Ok(due) => due,
            Err(e) => {
                eprintln!("agent {uid} trust publication failed: {e}");
                Some(now() + 5)
            }
        }
    } else {
        None
    };
    (uid, due)
}
pub(super) async fn worker(app: &App) {
    let queue = &app.inventory.trust;
    let mut pending = FuturesUnordered::new();
    let mut timers = Timers::default();
    let mut busy = HashSet::new();
    let mut dirty = HashSet::new();
    loop {
        let mut work = Work::default();
        timers.drain(now(), &mut work);
        for uid in work.agents {
            queue.queue(&uid);
        }
        while pending.len() < 8 {
            let Some(uid) = queue.pending.lock().unwrap().pop_first() else {
                break;
            };
            if busy.insert(uid.clone()) {
                pending.push(publish(app, uid));
            } else {
                dirty.insert(uid);
            }
        }
        tokio::select! {
            _=queue.changed.notified(), if pending.len()<8=>{},
            _=tokio::time::sleep(timers.delay(now()))=>{},
            Some((uid,due))=pending.next(), if !pending.is_empty()=>{
                busy.remove(&uid);
                if dirty.remove(&uid){queue.queue(&uid);}
                timers.set(Key::Agent(uid),due);
            }
        }
    }
}

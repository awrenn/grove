//! Serialize only conflicting operations. Never wait for a key with SQLite held.
//! Acquire agent keys in UID order, then a single revision or anonymous key.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

#[derive(Default)]
pub(crate) struct Keys(Arc<Mutex<HashMap<String, Weak<Entry>>>>);
struct Entry {
    key: String,
    map: Keys,
    lock: Arc<AsyncMutex<()>>,
}
impl Drop for Entry {
    fn drop(&mut self) {
        let mut map = self.map.0.lock().unwrap();
        if map
            .get(&self.key)
            .is_some_and(|w| std::ptr::eq(w.as_ptr(), self))
        {
            map.remove(&self.key);
        }
    }
}
pub(crate) struct Guard {
    _guard: OwnedMutexGuard<()>,
    _entry: Arc<Entry>,
}
impl Keys {
    pub async fn lock(&self, key: &str) -> Guard {
        let entry = {
            let mut map = self.0.lock().unwrap();
            map.get(key).and_then(Weak::upgrade).unwrap_or_else(|| {
                let entry = Arc::new(Entry {
                    key: key.into(),
                    map: Keys(self.0.clone()),
                    lock: Default::default(),
                });
                map.insert(key.into(), Arc::downgrade(&entry));
                entry
            })
        };
        Guard {
            _guard: entry.lock.clone().lock_owned().await,
            _entry: entry,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;

    #[tokio::test]
    async fn cancelled_waiters_leave_no_entries_or_second_gate() {
        let keys = Keys::default();
        let guard = keys.lock("owner").await;
        assert!(keys.lock("owner").now_or_never().is_none());
        for i in 0..1024 {
            let _other =
                tokio::time::timeout(std::time::Duration::from_secs(1), keys.lock(&i.to_string()))
                    .await
                    .unwrap();
        }
        assert_eq!(keys.0.lock().unwrap().len(), 1);
        assert!(keys.lock("owner").now_or_never().is_none());
        drop(guard);
        assert!(keys.0.lock().unwrap().is_empty());
    }
}

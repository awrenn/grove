//! Local navigation preferences only. No transport is opened to restore a selection.
use super::{Fleet, Page, View, navigation};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Navigation {
    page: Page,
    sidebar: bool,
    field_collapsed: bool,
    show_suspended: bool,
    folded: std::collections::HashSet<String>,
    selected: String,
    run_agent: Option<String>,
}

fn principal(context: &str) -> Option<String> {
    let dir = crate::chat::directory().ok()?;
    for (file, key) in [("session.json", "user"), ("identity.json", "id")] {
        let path = dir.join(file);
        if path.try_exists().ok()? {
            let v: serde_json::Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
            return Some(format!("grove:{}", v[key].as_str()?));
        }
    }
    let config = kube::config::Kubeconfig::read().ok()?;
    let entry = config
        .contexts
        .into_iter()
        .find(|c| c.name == context)?
        .context?;
    Some(format!("kube:{}:{}", entry.cluster, entry.user))
}

fn file_key(parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part);
    }
    format!("{:x}", hash.finalize())
}

fn write(path: &Path, data: &impl Serialize) -> io::Result<()> {
    let dir = path.parent().unwrap();
    fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut file, data)?;
    file.persist(path)?;
    Ok(())
}

#[derive(Default)]
pub struct State {
    dir: Option<PathBuf>,
    pending: Option<Navigation>,
}

impl State {
    pub fn load(context: &str, namespace: &str, profile: Option<&str>) -> Self {
        let root = env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| env::home_dir().map(|p| p.join(".local/state")));
        let Some((root, user)) = root.zip(principal(context)) else {
            return Self::default();
        };
        Self::at(
            root.join("grove"),
            context,
            namespace,
            &user,
            profile.unwrap_or_default(),
        )
    }

    fn at(root: PathBuf, context: &str, ns: &str, user: &str, profile: &str) -> Self {
        let dir = root.join(file_key(&[context, ns, user, profile]));
        let pending = fs::read(dir.join("view.json"))
            .ok()
            .and_then(|data| serde_json::from_slice(&data).ok());
        Self {
            dir: Some(dir),
            pending,
        }
    }

    pub fn view(&mut self, explicit_chat: bool) -> View {
        let mut view = View::default();
        if let Some(saved) = &mut self.pending {
            view.sidebar = saved.sidebar;
            view.field_collapsed = saved.field_collapsed;
            view.show_suspended = saved.show_suspended;
            view.folded = std::mem::take(&mut saved.folded);
            if explicit_chat {
                self.pending = None;
            } else {
                view.page = saved.page;
            }
        }
        view
    }

    pub fn restore_selection(&mut self, view: &mut View, fleet: &Fleet, history_ready: bool) {
        if view.page == Page::Runs && !history_ready {
            return;
        }
        let Some(saved) = self.pending.take() else {
            return;
        };
        if saved.page != view.page || !view.selected.is_empty() && view.page != Page::Runs {
            return;
        }
        view.selected = saved.selected;
        if view.page == Page::Field {
            let agent = fleet.agent(&view.selected);
            view.cave = navigation::restore_cave(
                view.cave,
                agent.is_some_and(|a| a.visible(view.show_suspended)),
                agent.is_some_and(|a| a.sleeping()),
            );
        } else if view.page == Page::Runs {
            let hidden = view.hidden(fleet);
            let runs: Vec<_> = fleet
                .runs
                .iter()
                .filter(|r| !hidden.contains(r.agent.as_str()))
                .collect();
            let same = |r: &&crate::model::Run| saved.run_agent.as_ref() == Some(&r.agent);
            let exact = runs
                .iter()
                .position(|r| r.uid == view.selected && (saved.run_agent.is_none() || same(r)));
            let index = navigation::choose_row(
                runs.len(),
                exact.unwrap_or(runs.len()),
                runs.iter().position(same).unwrap_or(runs.len()),
            );
            view.selected = runs.get(index).map(|r| r.uid.clone()).unwrap_or_default();
            return;
        }
        view.step(fleet, 0);
    }

    pub fn save(&self, view: &View, fleet: &Fleet) -> io::Result<()> {
        let Some(dir) = &self.dir else { return Ok(()) };
        let run_agent = (view.page == Page::Runs)
            .then(|| {
                fleet
                    .runs
                    .iter()
                    .find(|r| r.uid == view.selected)
                    .map(|r| r.agent.clone())
            })
            .flatten();
        write(
            &dir.join("view.json"),
            &Navigation {
                page: view.page,
                sidebar: view.sidebar,
                field_collapsed: view.field_collapsed,
                show_suspended: view.show_suspended,
                folded: view.folded.clone(),
                selected: view.selected.clone(),
                run_agent,
            },
        )
    }

    fn thread_path(&self, uid: &str) -> Option<PathBuf> {
        Some(
            self.dir
                .as_ref()?
                .join(format!("thread-{}.json", file_key(&[uid]))),
        )
    }

    pub fn thread(&self, uid: &str) -> Option<String> {
        serde_json::from_slice(&fs::read(self.thread_path(uid)?).ok()?).ok()
    }

    pub fn remember_thread(&self, uid: &str, id: &str) -> io::Result<()> {
        if let Some(path) = self.thread_path(uid) {
            write(&path, &id)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Agent, Run};
    fn agent(uid: &str, inactive: bool) -> Agent {
        Agent {
            uid: uid.into(),
            name: uid.into(),
            owner: String::new(),
            state: "Enabled".into(),
            runtime: String::new(),
            profiles: String::new(),
            inactive,
            doodles: Default::default(),
            appearance: Default::default(),
        }
    }

    #[test]
    fn selection_tracks_sleep_and_falls_back_when_removed() {
        let root = tempfile::tempdir().unwrap();
        let load = || State::at(root.path().into(), "ctx", "ns", "user", "profile");
        let mut fleet = Fleet {
            agents: vec![agent("a", false), agent("b", false)],
            ..Default::default()
        };
        let view = View {
            page: Page::Field,
            selected: "b".into(),
            field_collapsed: true,
            sidebar: true,
            show_suspended: true,
            folded: ["a".into()].into(),
            ..Default::default()
        };
        load().save(&view, &fleet).unwrap();
        fleet.agents[1].inactive = true;
        let mut state = load();
        let mut v = state.view(false);
        state.restore_selection(&mut v, &fleet, false);
        assert!(
            v.cave
                && v.selected == "b"
                && v.field_collapsed
                && v.sidebar
                && v.show_suspended
                && v.folded.contains("a")
        );
        fleet.agents.pop();
        let mut state = load();
        let mut v = state.view(false);
        state.restore_selection(&mut v, &fleet, false);
        assert!(!v.cave && v.selected == "a");
        assert!(load().view(true).page == Page::Tree);
    }

    #[test]
    fn scope_and_uid_isolate_threads_and_corrupt_state_is_ignored() {
        let root = tempfile::tempdir().unwrap();
        let load = |ctx, ns, user, profile| State::at(root.path().into(), ctx, ns, user, profile);
        let state = load("ctx", "ns", "user", "p");
        state.remember_thread("a", "first").unwrap();
        state.remember_thread("b", "second").unwrap();
        state.remember_thread("a", "third").unwrap();
        assert_eq!(state.thread("a").as_deref(), Some("third"));
        assert_eq!(state.thread("b").as_deref(), Some("second"));
        for other in [
            load("other", "ns", "user", "p"),
            load("ctx", "other", "user", "p"),
            load("ctx", "ns", "other", "p"),
            load("ctx", "ns", "user", "other"),
        ] {
            assert!(other.thread("a").is_none());
        }
        fs::write(state.dir.unwrap().join("view.json"), b"{").unwrap();
        assert!(load("ctx", "ns", "user", "p").view(false).page == Page::Tree);
    }

    #[test]
    fn runs_wait_for_history_and_fall_back_to_the_same_agent() {
        let root = tempfile::tempdir().unwrap();
        let load = || State::at(root.path().into(), "ctx", "ns", "user", "");
        let run = |uid: &str, agent: &str| Run {
            uid: uid.into(),
            agent: agent.into(),
            name: uid.into(),
            phase: "Succeeded".into(),
            activity: None,
            started: String::new(),
        };
        let mut fleet = Fleet {
            runs: vec![run("other", "b"), run("old", "a")],
            ..Default::default()
        };
        let view = View {
            page: Page::Runs,
            selected: "old".into(),
            ..Default::default()
        };
        load().save(&view, &fleet).unwrap();
        let mut state = load();
        let mut v = state.view(false);
        fleet.runs.pop();
        state.restore_selection(&mut v, &fleet, false);
        v.step(&fleet, 0);
        fleet.runs.push(run("new", "a"));
        state.restore_selection(&mut v, &fleet, true);
        assert_eq!(v.selected, "new");
    }
}

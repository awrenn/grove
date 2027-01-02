//! Resolve current, namespaced grants at each authenticated request.
mod backups;
use super::*;
use crate::resources::*;
use agent_operator::identity::permitted;
use kube::{
    api::{DeleteParams, ListParams, Patch, PatchParams, PostParams, Preconditions},
    ResourceExt,
};
use std::collections::{BTreeMap, HashSet};

pub(crate) struct Access {
    human: String,
    admin: bool,
    pub(super) groups: HashSet<String>,
    grants: Vec<policy::Grant>,
}
impl Access {
    pub(super) async fn load(app: &App, device: &str) -> Result<Self> {
        let (human, admin) = {
            let db = app.db.lock().await;
            let c = db.connection();
            let h = principal(c, device)?;
            let admin = c.query_row("SELECT admin FROM grove_users WHERE human=?", [&h], |r| {
                r.get::<_, bool>(0)
            })?;
            (h, admin)
        };
        let user = human.strip_prefix("human:").context("invalid principal")?;
        let (groups, grants) = app.policy.lookup(user)?;
        let admin = admin
            || grants
                .iter()
                .any(|(b, _)| b.spec.role == "admin" && b.spec.selector.match_labels.is_empty());
        Ok(Self {
            human,
            admin,
            groups,
            grants,
        })
    }
    pub(crate) fn admin(&self) -> bool {
        self.admin
    }
    fn matching<'a>(
        &'a self,
        labels: &'a BTreeMap<String, String>,
    ) -> impl Iterator<Item = &'a policy::Grant> {
        self.grants.iter().filter(move |(b, _)| {
            b.spec
                .selector
                .match_labels
                .iter()
                .all(|(k, v)| labels.get(k) == Some(v))
        })
    }
    fn operator(
        &self,
        labels: &BTreeMap<String, String>,
        protected: bool,
        child: Option<&Agent>,
    ) -> bool {
        permitted(
            self.admin,
            self.matching(labels)
                .any(|(b, _)| b.spec.role == "operator")
                || child.is_some_and(|a| self.child_grant(a, CHILD_OPERATOR)),
            false,
            true,
            protected,
        )
    }
    fn backup_manager(&self, a: &Agent, protected: bool) -> bool {
        permitted(
            self.admin,
            self.matching(a.labels())
                .any(|(b, _)| b.spec.role == "backup-manager"),
            false,
            true,
            protected,
        )
    }
    fn child_grant(&self, a: &Agent, annotation: &str) -> bool {
        a.metadata.name.as_deref() != Some(ROOT)
            && a.spec.creator.is_some()
            && a.annotations().get(annotation) == Some(&self.human)
    }
    pub(super) fn interact(&self, a: &Agent) -> bool {
        permitted(
            self.admin,
            self.matching(a.labels())
                .any(|(b, _)| b.spec.role == "operator"),
            self.matching(a.labels())
                .any(|(b, _)| b.spec.role == "user")
                || self.child_grant(a, CHILD_USER)
                || self.child_grant(a, CHILD_OPERATOR),
            false,
            false,
        )
    }
    pub(crate) fn visible(&self, a: &Agent) -> bool {
        self.interact(a)
            || self
                .matching(a.labels())
                .any(|(b, _)| b.spec.role.contains('/'))
    }
    pub(super) fn service_grant(&self, a: &Agent, role: &str) -> Result<Value> {
        ensure!(role.contains('/'), "application role required");
        let mut found = self
            .matching(a.labels())
            .filter(|(b, _)| b.spec.role == role);
        let (b, g) = found.next().context("missing grant")?;
        ensure!(found.next().is_none(), "ambiguous application grants");
        Ok(
            json!({"role":role,"metadata":b.spec.metadata,"binding":b.name_any(),"revision":b.resource_version().context("binding version")?,
            "group":g.as_ref().map(|g|json!({"name":g.name_any(),"revision":g.resource_version()}))}),
        )
    }
}
fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .context("missing value")
}
fn checked_name(name: &str) -> Result<&str> {
    ensure!(
        (1..=63).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
        "invalid name"
    );
    Ok(name)
}
async fn fleet(app: &App, access: &Access, history: Option<&str>) -> Result<Value> {
    let agents = app.agents.list(&ListParams::default()).await?;
    let mut items = vec![];
    let mut visible = HashSet::new();
    for a in agents {
        if access.visible(&a) {
            visible.insert(a.id());
            items.push(json!(a));
        }
    }
    let mut runs = app
        .runs
        .list(&ListParams::default().labels(crate::resources::LIVE_RUNS))
        .await?
        .items;
    let mut next = None;
    if let Some(cursor) = history {
        let mut params = ListParams::default()
            .labels(crate::resources::HISTORY)
            .limit(50);
        if !cursor.is_empty() {
            params = params.continue_token(cursor);
        }
        let page = app.runs.list(&params).await?;
        next = page.metadata.continue_.filter(|v| !v.is_empty());
        runs.extend(page.items);
    }
    for r in runs {
        let uid = r.status.as_ref().and_then(|s| s.agent_uid.as_ref()).or(r
            .spec
            .invocation
            .agent_uid
            .as_ref());
        if access.admin || uid.is_some_and(|v| visible.contains(v)) {
            items.push(json!(r));
        }
    }
    for s in app.schedules.list(&ListParams::default()).await? {
        if access.admin
            || s.spec
                .invocation
                .agent_uid
                .as_ref()
                .is_some_and(|v| visible.contains(v))
        {
            items.push(json!(s));
        }
    }
    for item in &mut items {
        if let Some(m) = item["metadata"].as_object_mut() {
            if let Some(ann) = m.get_mut("annotations").and_then(Value::as_object_mut) {
                ann.retain(|k, _| {
                    k == crate::appearance::ANNOTATION
                        || k.starts_with(crate::appearance::doodle::PREFIX)
                });
            }
            if let Some(fields) = m.get_mut("managedFields").and_then(Value::as_array_mut) {
                for f in fields {
                    *f = json!({"time":f["time"],"subresource":f["subresource"]});
                }
            }
        }
        let spec = &item["spec"];
        item["spec"] = json!({
            "invocation":{"agentUid":spec["invocation"]["agentUid"]},
            "services":spec["services"],"retired":spec["retired"],"suspended":spec["suspended"],"owner":spec["owner"],"cron":spec["cron"],
            "timezone":spec["timezone"],"runtime":{"mode":spec["runtime"]["mode"],
                "sleepPolicy":spec["runtime"]["sleepPolicy"],"idleSeconds":spec["runtime"]["idleSeconds"]},
            "definition":{"profiles":spec["definition"]["profiles"]}
        });
    }
    Ok(json!({"items":items,"continue":next}))
}
pub(super) async fn handle(app: &App, caller: sessions::Caller<'_>, v: &Value) -> Result<Value> {
    let device = caller.credential();
    let access = Access::load(app, device).await?;
    let op = field(v, "action")?;
    if op == "history" {
        // The first page uses an empty cursor. Only subsequent pages have a continuation token.
        let cursor = v["cursor"].as_str().context("expected history cursor")?;
        return super::fleet::history(app, &access, cursor).await;
    }
    if op == "fleet" {
        return fleet(app, &access, v["history"].as_str()).await;
    }
    if matches!(op, "rotate-federation-key" | "revoke-federation-key") {
        ensure!(
            access.admin() && app.sts.is_some(),
            "administrator and issuer required"
        );
        return crate::sts::manage(
            app.db.lock().await.connection(),
            device,
            "federation",
            op,
            v,
        );
    }
    let name = checked_name(field(v, "name")?)?;
    if op == "create" {
        let labels: BTreeMap<String, String> = serde_json::from_value(v["labels"].clone())?;
        ensure!(access.operator(&labels, false, None), "scope denied");
        ensure!(
            !crate::resources::reserved_name(name),
            "deployment managed name"
        );
        let created = app
            .create_labeled_agent(
                name,
                Definition {
                    instructions: field(v, "instructions")?.into(),
                    ..Default::default()
                },
                &app.root,
                &app.root,
                Some(labels),
                None,
            )
            .await?;
        return Ok(json!({"uid":created.id()}));
    }
    let a = app.agents.get(name).await?;
    let uid = a.id();
    if op == "resolve" {
        ensure!(
            (access.visible(&a) || access.backup_manager(&a, uid == app.root))
                && a.metadata.deletion_timestamp.is_none(),
            "agent unavailable"
        );
        return Ok(json!({"uid":uid}));
    }
    ensure!(
        v["uid"] == uid && a.metadata.deletion_timestamp.is_none(),
        "agent replaced"
    );
    ensure!(
        !a.spec.retired
            || matches!(
                op,
                "retire" | "runStatus" | "delete" | "getBackup" | "deleteBackup" | "pauseBackup"
            ),
        "agent permanently retired"
    );
    if matches!(
        op,
        "getBackup"
            | "createBackup"
            | "updateBackup"
            | "pauseBackup"
            | "resumeBackup"
            | "deleteBackup"
    ) {
        ensure!(
            access.backup_manager(&a, uid == app.root),
            "backup manager required"
        );
        return backups::manage(app, &a, op, v).await;
    }

    if matches!(op, "rotate-identity-key" | "revoke-identity-key") {
        ensure!(
            access.admin() && app.sts.is_some(),
            "administrator and issuer required"
        );
        return crate::sts::manage(app.db.lock().await.connection(), device, &uid, op, v);
    }
    if op == "token" {
        let a = crate::revision::serving(app.client.clone(), a).await?;
        let service = field(v, "service")?;
        ensure!(a.enabled(), "disabled");
        let role = &a
            .selected()?
            .get(service)
            .context("service unavailable")?
            .access;
        let grant = access.service_grant(&a, role)?;
        let reply = tokens::issue(app.db.lock().await.connection(), caller, &a, service, grant)?;
        return Ok(reply);
    }
    if matches!(op, "rotate-key" | "revoke-key" | "revoke-token") {
        ensure!(access.admin(), "admin required");
        let reply = tokens::manage(
            app.db.lock().await.connection(),
            &uid,
            op,
            v["id"].as_str().unwrap_or_default(),
        )?;
        // Schedule expiry or retry even if the requesting client disconnects.
        struct Requeue<'a>(&'a App, &'a str);
        impl Drop for Requeue<'_> {
            fn drop(&mut self) {
                self.0.inventory.queue_trust(self.1);
            }
        }
        let _requeue = Requeue(app, &uid);
        trust::sync(app, &a).await?;
        return Ok(reply);
    }
    ensure!(
        access.operator(a.labels(), uid == app.root, Some(&a)),
        "operator required"
    );
    let guard = || -> Result<Value> {
        Ok(json!({"uid":uid,"resourceVersion":a.resource_version().context("missing version")?}))
    };
    let delete = |object_uid: Option<String>, resource_version: Option<String>| DeleteParams {
        preconditions: Some(Preconditions {
            uid: object_uid,
            resource_version,
        }),
        ..Default::default()
    };
    match op {
        "resources" | "setResources" => {
            let policy = crate::sizing::Policy::load()?;
            let secure = a.runtime_class()?.is_some();
            let current = a.spec.resources.unwrap_or(policy.defaults);
            let mut current_response = json!({"uid":uid,"resources":current,"secure":secure,"inherited":a.spec.resources.is_none(),"defaults":policy.defaults,"maximum":policy.maximum,"sharedGpu":policy.shared_gpu});
            if op == "resources" {
                return Ok(current_response);
            }
            if v["previous"] != json!(a.spec.resources)
                || !v.as_object().is_some_and(|o| o.contains_key("previous"))
            {
                current_response["problem"] = json!("Resources changed. Reopen the editor.");
                return Ok(current_response);
            }
            let requested: Option<crate::sizing::Allocation> =
                serde_json::from_value(v.get("resources").context("missing resources")?.clone())?;
            if let Err(e) = policy.check(requested.unwrap_or(policy.defaults), secure) {
                current_response["problem"] = json!(e.to_string());
                return Ok(current_response);
            }
            let updated = app
                .agents
                .patch(
                    name,
                    &PatchParams::default(),
                    &Patch::Merge(json!({"metadata":guard()?,"spec":{"resources":requested}})),
                )
                .await?;
            ensure!(updated.spec.resources == requested, "update Agent CRD");
            app.inventory.edited(&uid, Some(&updated));
            return Ok(json!({"uid":uid,"saved":true}));
        }
        "retire" => {
            ensure!(
                uid != app.root && !a.annotations().contains_key(crate::reconcile::TEMPORARY),
                "protected agent"
            );
            if !a.spec.retired {
                ensure!(app.backup_claim.is_some(), "encrypted backups required");
                let _guard = app.db.agents.lock(&uid).await;
                let updated = app
                    .agents
                    .patch(
                        name,
                        &PatchParams::default(),
                        &Patch::Merge(json!({
                            "metadata":guard()?, "spec":{"retired":true}
                        })),
                    )
                    .await?;
                ensure!(
                    updated.spec.retired,
                    "retirement requires updated Agent CRD"
                );
                app.inventory.edited(&uid, Some(&updated));
                app.inventory.backup_changed(&uid);
            }
        }
        "suspend" | "force-suspend" | "resume" | "instructions" => {
            let mut metadata = guard()?;
            if op == "force-suspend" {
                metadata["annotations"][FORCE_SUSPEND] = json!("true");
            } else if op == "resume" && a.annotations().contains_key(FORCE_SUSPEND) {
                metadata["annotations"][FORCE_SUSPEND] = Value::Null;
            }
            let spec = if op == "instructions" {
                let mut definition = a.spec.definition.clone();
                definition.instructions = field(v, "instructions")?.into();
                definition.caps(&a.spec.revoked)?;
                json!({"definition":{"instructions":definition.instructions}})
            } else {
                json!({"suspended":op!="resume"})
            };
            app.agents
                .patch(
                    name,
                    &PatchParams::default(),
                    &Patch::Merge(json!({"metadata":metadata,"spec":spec})),
                )
                .await?;
        }
        "delete" => {
            ensure!(
                !a.spec.retired
                    || (access.admin() && a.status.as_ref().is_some_and(|s| s.phase == "Retired")),
                "cannot delete retirement in progress or without admin"
            );
            ensure!(uid != app.root, "protected root");
            app.agents
                .delete(name, &delete(a.uid(), a.resource_version()))
                .await?;
        }
        "runStatus" => {
            // Admission precedes the SQLite row. Use the exact run CR for queued
            // and rejected runs too, and never substitute a later run by name.
            let run_name = checked_name(field(v, "runName")?)?;
            let run_uid = field(v, "runUid")?;
            let run = app.runs.get(run_name).await?;
            ensure!(
                run.metadata.uid.as_deref() == Some(run_uid)
                    && crate::watch::fleet::owner(&run) == uid
                    && run.spec.invocation.agent_uid.as_deref() == Some(uid.as_str()),
                "run unavailable"
            );
            let phase = run
                .status
                .as_ref()
                .map(|s| s.phase.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("Pending");
            let terminal = crate::reconcile::terminal(&run.status);
            let result = if terminal {
                use rusqlite::OptionalExtension;
                let receipt: Option<String> = app
                    .db
                    .lock()
                    .await
                    .connection()
                    .query_row(
                        "SELECT receipt FROM runtime JOIN runs ON runs.uid=runtime.run
                     WHERE runs.uid=? AND runs.agent=? AND receipt IS NOT NULL",
                        params![run_uid, uid],
                        |r| r.get(0),
                    )
                    .optional()?;
                receipt
                    .map(|raw| serde_json::from_str::<Value>(&raw))
                    .transpose()?
                    .and_then(|mut r| r.get_mut("answer").map(Value::take))
            } else {
                None
            };
            return Ok(json!({"name":run_name,"uid":run_uid,"agentUid":uid,
                "phase":phase,"terminal":terminal,"result":result}));
        }
        "run" | "schedule" => {
            ensure!(a.enabled(), "suspended");
            let inv = Invocation::named(uid.clone(), field(v, "task")?.into());
            inv.validate()?;
            let id = uuid::Uuid::new_v4().simple().to_string();
            if op == "run" {
                let run = app
                    .submit(&format!("run-{id}"), AgentRunSpec::new(inv), &a)
                    .await?;
                return Ok(json!({"name":run.name_any(),"uid":run.uid()}));
            }
            let spec = AgentScheduleSpec {
                invocation: inv,
                cron: field(v, "cron")?.into(),
                timezone: field(v, "timezone")?.into(),
                owner: Some(app.root.clone()),
                creator: Some(app.root.clone()),
                suspended: false,
            };
            spec.tick(crate::reconcile::now())?;
            let mut s = AgentSchedule::new(&format!("schedule-{id}"), spec);
            s.metadata.finalizers = Some(vec![FINAL.into()]);
            let s = app.schedules.create(&PostParams::default(), &s).await?;
            return Ok(json!({"name":s.name_any(),"uid":s.uid()}));
        }
        "unschedule" | "pauseSchedule" | "resumeSchedule" => {
            let key = checked_name(field(v, "schedule")?)?;
            let s = app.schedules.get(key).await?;
            ensure!(
                s.spec.invocation.agent_uid.as_deref() == Some(&uid)
                    && s.spec.invocation.inline.is_none(),
                "wrong target"
            );
            if op == "unschedule" {
                app.schedules
                    .delete(key, &delete(s.uid(), s.resource_version()))
                    .await?;
            } else {
                app.schedules.patch(key,&PatchParams::default(),&Patch::Merge(json!({"metadata":{"uid":s.uid(),"resourceVersion":s.resource_version().context("missing version")?},"spec":{"suspended":op=="pauseSchedule"}}))).await?;
            }
        }
        _ => anyhow::bail!("unknown action"),
    }
    Ok(json!({"uid":uid}))
}

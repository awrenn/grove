//! Companions connect directly to a dedicated supervisor application listener.
use crate::{
    resources::*,
    workload::{Group, Member},
    App,
};
use anyhow::{ensure, Context, Result};
use k8s_openapi::api::core::v1::{Pod, Service};
use k8s_openapi::api::networking::v1::NetworkPolicy;
use kube::{
    api::{DeleteParams, PostParams, Preconditions},
    Api, Resource, ResourceExt,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Debug, PartialEq)]
struct Workload {
    pod: Option<Pod>,
    service: Option<Service>,
    ingress: NetworkPolicy,
    egress: Option<NetworkPolicy>,
    gateway_only: bool,
}

struct Route<'a> {
    group: Option<Group>,
    image: &'a str,
    workspace: &'a str,
    host: &'a str,
    ip: &'a str,
    port: u16,
    node: &'a str,
}

fn target_identity<'a>(
    agent: &Agent,
    run: &AgentRun,
    row: &'a Value,
    workspace: &str,
) -> Result<(String, String, &'a str, &'a str)> {
    let uid = run.uid().context("run")?;
    let who = agent.id();
    let target = format!("t-{}", agent.workload());
    let physical = row["id"].as_str().context("sandbox")?;
    let process = row["main_process_instance_id"]
        .as_str()
        .context("process")?;
    ensure!(
        !physical.is_empty()
            && !process.is_empty()
            && row["workspace"] == workspace
            && row["name"] == target
            && row["phase"] == "Ready"
            && row["labels"]["agents.grove/agent"] == who
            && row["labels"]["runtime.grove/run"] == uid,
        "companion target mismatch"
    );
    Ok((uid, who, physical, process))
}

fn gateway_only(clients: &[BTreeMap<String, String>]) -> bool {
    matches!(clients, [one] if one.len() == 1 && one.get("app").is_some_and(|app| app == "grove-gateway"))
}

// Shared clients have their own lifecycle. Publish only a TCP Service and a
// same-namespace ingress grant, both tied to the current run.
fn shared(
    agent: &Agent,
    run: &AgentRun,
    row: &Value,
    route: &Route,
    clients: &[BTreeMap<String, String>],
    service: &str,
    target_port: u16,
) -> Result<Workload> {
    let (uid, who, physical, _) = target_identity(agent, run, row, route.workspace)?;
    ensure!(
        !clients.is_empty() && clients.iter().all(|labels| !labels.is_empty()),
        "empty shared client selector"
    );
    let peers: Vec<_> = clients
        .iter()
        .map(|labels| json!({"podSelector":{"matchLabels":labels}}))
        .collect();
    let selector = json!({"openshell.ai/boundary-role":"supervisor","openshell.ai/boundary-pair":physical,"openshell.ai/sandbox-id":physical});
    let mut owner = run.controller_owner_ref(&()).context("owner")?;
    owner.block_owner_deletion = Some(false);
    let mut meta = json!({"name":crate::services::application_name(&who, service),"labels":{("workloads.grove/run"):uid},"ownerReferences":[owner]});
    let policy = serde_json::from_value(
        json!({"apiVersion":"networking.k8s.io/v1","kind":"NetworkPolicy","metadata":meta,
        "spec":{"podSelector":{"matchLabels":selector},"policyTypes":["Ingress"],"ingress":[{"from":peers,"ports":[{"port":route.port,"protocol":"TCP"}]}]}}),
    )?;
    let spec = json!({"selector":selector,"ports":[{"name":crate::services::APP_PORT_NAME,"port":route.port,"protocol":"TCP","targetPort":route.port}]});
    meta["annotations"] = json!({("workloads.grove/application-host"):route.host,("workloads.grove/application-service"):service,("workloads.grove/application-port"):target_port.to_string(),("workloads.grove/config"):hash(&format!("{spec}/{}/{service}/{target_port}",route.host))});
    let svc = serde_json::from_value(
        json!({"apiVersion":"v1","kind":"Service","metadata":meta,"spec":spec}),
    )?;
    Ok(Workload {
        pod: None,
        service: Some(svc),
        ingress: policy,
        egress: None,
        gateway_only: gateway_only(clients),
    })
}

fn manifests(
    agent: &Agent,
    run: &AgentRun,
    row: &Value,
    spec: &Companion,
    route: &Route,
) -> Result<Workload> {
    let Route {
        image,
        workspace,
        host,
        ip,
        port,
        node,
        ..
    } = *route;
    let (uid, who, physical, process) = target_identity(agent, run, row, workspace)?;
    ensure!(
        !spec.image.trim().is_empty() && spec.image != image,
        "invalid companion image"
    );
    ensure!(
        !matches!(
            spec.secret_ref.as_deref(),
            Some("openshell-client-tls" | "grove-application-tls")
        ),
        "reserved infrastructure credential"
    );
    let name = key("grove-", &format!("{who}/{}", spec.name));
    let mut label = json!({("workloads.grove/run"):uid,("workloads.grove/companion"):spec.name,
        ("workloads.grove/attachment"):key("a-", &format!("{physical}/{process}"))});
    if spec.kubernetes_api {
        label["workloads.grove/kubernetes-api"] = json!("true");
    }
    let mut meta = json!({"name":name,"labels":label,"ownerReferences":[run.controller_owner_ref(&()).context("owner")?]});
    meta["ownerReferences"][0]["blockOwnerDeletion"] = json!(false);
    let mut names = std::collections::HashSet::new();
    let mut ports = std::collections::HashSet::new();
    let mut published = vec![];
    let mut listeners = vec![];
    for port in &spec.ports {
        ensure!(
            port.port > 0
                && port.target_port > 0
                && names.insert(&port.name)
                && ports.insert(port.port),
            "invalid or duplicate companion port"
        );
        published.push(json!({"name":port.name,"port":port.port,"targetPort":port.target_port}));
        listeners.push(json!({"name":port.name,"containerPort":port.target_port}));
    }
    let service = if published.is_empty() {
        None
    } else {
        let service_spec = json!({"selector":label,"ports":published});
        let mut sm = meta.clone();
        sm["annotations"] = json!({("workloads.grove/config"):hash(&service_spec.to_string())});
        Some(serde_json::from_value(
            json!({"apiVersion":"v1","kind":"Service","metadata":sm,"spec":service_spec}),
        )?)
    };
    let policy_spec = json!({
        "podSelector":{"matchLabels":{"openshell.ai/boundary-role":"supervisor","openshell.ai/boundary-pair":physical,"openshell.ai/sandbox-id":physical}},
        "policyTypes":["Ingress"],
        "ingress":[{"from":[{"podSelector":{"matchLabels":label}}],"ports":[{"port":port,"protocol":"TCP"}]}]
    });
    let policy = serde_json::from_value(
        json!({"apiVersion":"networking.k8s.io/v1","kind":"NetworkPolicy","metadata":meta,"spec":policy_spec}),
    )?;
    let mut outbound = meta.clone();
    outbound["name"] = json!(format!("{name}-egress"));
    let egress = serde_json::from_value(json!({
        "apiVersion":"networking.k8s.io/v1","kind":"NetworkPolicy","metadata":outbound,
        "spec":{"podSelector":{"matchLabels":label},"policyTypes":["Egress"],
            "egress":[{"to":[{"podSelector":policy_spec["podSelector"]}],
                       "ports":policy_spec["ingress"][0]["ports"]}]}
    }))?;
    let mut mounts = vec![json!({"name":"trust","mountPath":"/grove-ca","readOnly":true})];
    let mut volumes = vec![json!({"name":"trust","configMap":{"name":"grove-application-ca"}})];
    if let Some(config) = &spec.config_ref {
        ensure!(!config.is_empty(), "empty ConfigMap reference");
        volumes.push(json!({"name":"config","configMap":{"name":config}}));
        mounts.push(json!({"name":"config","mountPath":"/config","readOnly":true}));
    }
    if let Some(secret) = &spec.secret_ref {
        ensure!(!secret.is_empty(), "empty Secret reference");
        volumes.push(json!({"name":"store","secret":{"secretName":secret,"defaultMode":288}}));
        mounts.push(json!({"name":"store","mountPath":"/store","readOnly":true}));
    }
    if spec.kubernetes_api {
        volumes.push(json!({"name":"api","projected":{"defaultMode":288,"sources":[
            {"serviceAccountToken":{"path":"token","expirationSeconds":3600}},
            {"configMap":{"name":"kube-root-ca.crt","items":[{"key":"ca.crt","path":"ca.crt"}]}},
            {"downwardAPI":{"items":[{"path":"namespace","fieldRef":{"fieldPath":"metadata.namespace"}}]}}
        ]}}));
        mounts.push(json!({"name":"api","mountPath":"/var/run/secrets/kubernetes.io/serviceaccount","readOnly":true}));
    }
    let secure = json!({"allowPrivilegeEscalation":false,"readOnlyRootFilesystem":true,"capabilities":{"drop":["ALL"]}});
    let mut side = json!({"name":"companion","image":spec.image,"securityContext":secure,
        "env":[{"name":"GROVE_ENDPOINT","value":format!("wss://{host}:{port}/")},{"name":"GROVE_CA","value":"/grove-ca/ca.crt"},{"name":"GROVE_STORE","value":"/store"},
        {"name":"GROVE_CONFIG","value":"/config"},{"name":"GROVE_OPTIONS","value":serde_json::to_string(&spec.options)?},{"name":"GROVE_AGENT","value":who},{"name":"GROVE_AGENT_LABELS","value":serde_json::to_string(agent.labels())?},{"name":"GROVE_COMPANION","value":spec.name}],
        "ports":listeners,"volumeMounts":mounts});
    let group = route.group.as_ref().context("missing workload identity")?;
    group.check(&who, &uid)?;
    for (name, value) in group.environment(Member::Companion(&spec.name)) {
        side["env"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":name,"value":value}));
    }
    let mut podspec = json!({
        "automountServiceAccountToken":false,"enableServiceLinks":false,
        "nodeSelector":{"kubernetes.io/hostname":node},
        "imagePullSecrets":serde_json::from_str::<Vec<Value>>(&std::env::var("GROVE_PULL_SECRETS").unwrap_or_else(|_|"[]".into()))?,
        "securityContext":{"runAsNonRoot":true,"runAsUser":10001,"runAsGroup":10001,"fsGroup":10001,"seccompProfile":{"type":"RuntimeDefault"}},
        "hostAliases":[{"ip":ip,"hostnames":[host]}],
        "containers":[side],
        "volumes":volumes
    });
    if spec.kubernetes_api {
        podspec["serviceAccountName"] = json!(format!("companion-{who}.{}", spec.name));
    }
    meta["annotations"] = json!({("workloads.grove/config"):hash(&format!("{podspec}/{label}"))});
    Ok(Workload {
        pod: Some(serde_json::from_value(
            json!({"apiVersion":"v1","kind":"Pod","metadata":meta,"spec":podspec}),
        )?),
        service,
        ingress: policy,
        egress: Some(egress),
        gateway_only: false,
    })
}
fn owned(obj: &impl ResourceExt, run: &str) -> Result<DeleteParams> {
    ensure!(
        obj.owner_references()
            .iter()
            .any(|o| o.uid == run && o.kind == "AgentRun" && o.controller == Some(true))
            && obj
                .labels()
                .get("workloads.grove/run")
                .is_some_and(|v| v == run),
        "foreign companion"
    );
    Ok(DeleteParams {
        preconditions: Some(Preconditions {
            uid: Some(obj.uid().context("resource uid")?),
            resource_version: obj.resource_version(),
        }),
        ..Default::default()
    })
}
// Record intent before creating either resource. A restart can then resume
// partial creation or removal without Pod/Service list permissions.
pub(super) async fn tracked(app: &App, uid: &str) -> Result<Vec<String>> {
    let db = app.db.lock().await;
    let mut stmt = db
        .connection()
        .prepare("SELECT name FROM companions WHERE run=?")?;
    let names = stmt
        .query_map([uid], |r| r.get(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(names)
}

async fn retire(app: &App, uid: &str, name: &str) -> Result<bool> {
    let services = Api::<Service>::default_namespaced(app.client.clone());
    let pods = Api::<Pod>::default_namespaced(app.client.clone());
    if let Some(s) = services.get_opt(name).await? {
        let params = owned(&s, uid)?;
        if s.metadata.deletion_timestamp.is_none() {
            services.delete(name, &params).await?;
        }
    }
    if let Some(p) = pods.get_opt(name).await? {
        let params = owned(&p, uid)?;
        if p.metadata.deletion_timestamp.is_none() {
            pods.delete(name, &params).await?;
        }
    }
    let policies = Api::<NetworkPolicy>::default_namespaced(app.client.clone());
    // Keep network restrictions through the pod's termination grace period.
    if pods.get_opt(name).await?.is_some() {
        return Ok(true);
    }
    for policy_name in [name, &format!("{name}-egress")] {
        if let Some(policy) = policies.get_opt(policy_name).await? {
            let params = owned(&policy, uid)?;
            if policy.metadata.deletion_timestamp.is_none() {
                policies.delete(policy_name, &params).await?;
            }
            if policies.get_opt(policy_name).await?.is_some() {
                return Ok(true);
            }
        }
    }
    if services.get_opt(name).await?.is_some() {
        return Ok(true);
    }
    app.db
        .lock()
        .await
        .connection()
        .execute("DELETE FROM companions WHERE run=? AND name=?", [uid, name])?;
    Ok(false)
}

pub async fn remove(app: &App, uid: &str) -> Result<()> {
    reconcile(app, uid, BTreeMap::new()).await.map(|_| ())
}

fn desired(
    agent: &Agent,
    run: &AgentRun,
    row: &Value,
    specs: &[Companion],
    route: &Route,
) -> Result<BTreeMap<String, Workload>> {
    let mut desired = BTreeMap::new();
    for spec in specs {
        let item = manifests(agent, run, row, spec, route)?;
        ensure!(
            desired.insert(item.ingress.name_any(), item).is_none(),
            "duplicate companion name"
        );
    }
    Ok(desired)
}

// OpenShell assigns the empty service name to the launch-time --expose
// endpoint. All other endpoints use the exact deployment service name.
fn application_hosts(
    page: &Value,
    target: &str,
    workspace: &str,
    domain: &str,
    expected: &BTreeMap<&str, u16>,
) -> Result<BTreeMap<String, String>> {
    let services = page["services"].as_array().context("no services")?;
    ensure!(
        page["next_page_token"]
            .as_str()
            .unwrap_or_default()
            .is_empty(),
        "incomplete application inventory"
    );
    let mut hosts = BTreeMap::new();
    for s in services {
        let name = match s["service"].as_str().context("missing service name")? {
            "" => "app",
            "app" => anyhow::bail!("ambiguous app service"),
            n => n,
        };
        let port = expected.get(name).context("unexpected application")?;
        ensure!(
            s["sandbox"] == target && s["workspace"] == workspace && s["target_port"] == *port,
            "wrong application"
        );
        let uri: axum::http::Uri = s["application_url"]
            .as_str()
            .context("no application URL")?
            .parse()?;
        let host = uri.host().context("missing app host")?;
        let label = host
            .strip_suffix(&format!(".{domain}"))
            .context("wrong application domain")?;
        ensure!(
            uri.scheme_str() == Some("https")
                && uri.path() == "/"
                && uri.query().is_none()
                && !label.is_empty()
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "invalid app URL"
        );
        ensure!(
            hosts
                .insert(name.to_owned(), host.to_ascii_lowercase())
                .is_none(),
            "duplicate application"
        );
    }
    ensure!(
        hosts
            .values()
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            == hosts.len(),
        "duplicate application host"
    );
    Ok(hosts)
}

async fn inventory(target: &str) -> Result<Value> {
    let mut entries = vec![];
    let mut token = String::new();
    loop {
        let mut args = vec!["service", "list", target];
        if !token.is_empty() {
            args.extend(["--page-token", token.as_str()]);
        }
        let page = crate::runtime::get(&args).await?;
        let batch = page["services"].as_array().context("no services")?;
        entries.extend_from_slice(batch);
        ensure!(entries.len() <= 1024, "too many application routes");
        token = page["next_page_token"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        if token.is_empty() {
            return Ok(json!({"services":entries}));
        }
        ensure!(!batch.is_empty(), "empty application page");
    }
}

pub(crate) async fn routes(
    target: &str,
    workspace: &str,
    domain: &str,
    expected: &BTreeMap<&str, u16>,
) -> Result<BTreeMap<String, String>> {
    let page = inventory(target).await?;
    let hosts = application_hosts(&page, target, workspace, domain, expected)?;
    if hosts.len() == expected.len() {
        return Ok(hosts);
    }
    for (&name, &port) in expected {
        if name != "app" && !hosts.contains_key(name) {
            crate::runtime::expose(target, name, port).await?;
        }
    }
    let page = inventory(target).await?;
    let hosts = application_hosts(&page, target, workspace, domain, expected)?;
    ensure!(hosts.len() == expected.len(), "missing application");
    Ok(hosts)
}

fn listener(pod: &Pod, physical: &str) -> Result<(String, u16)> {
    ensure!(
        pod.metadata.deletion_timestamp.is_none()
            && pod
                .labels()
                .get("openshell.ai/boundary-role")
                .is_some_and(|v| v == "supervisor")
            && ["openshell.ai/boundary-pair", "openshell.ai/sandbox-id"]
                .iter()
                .all(|k| pod.labels().get(*k).is_some_and(|v| v == physical)),
        "wrong dedicated supervisor"
    );
    let ip = pod
        .status
        .as_ref()
        .and_then(|s| s.pod_ip.as_deref())
        .context("supervisor IP pending")?
        .parse::<std::net::IpAddr>()?;
    let port = pod
        .spec
        .as_ref()
        .and_then(|s| s.containers.iter().find(|c| c.name == "supervisor"))
        .and_then(|c| c.ports.as_ref())
        .and_then(|ports| ports.iter().find(|p| p.name.as_deref() == Some("app")))
        .context("supervisor has no app listener")?
        .container_port;
    ensure!(
        port >= 1024 && !matches!(port, 5500 | 5501),
        "invalid listener port"
    );
    Ok((ip.to_string(), port.try_into()?))
}

pub(crate) fn runtime_ready(db: &rusqlite::Connection, run: &str) -> Result<bool> {
    Ok(db
        .prepare(
            "SELECT 1 FROM runtime_ready r JOIN workloads w USING(run)
        WHERE r.run=? AND w.lost=0 AND w.sandbox=r.sandbox AND w.process=r.process",
        )?
        .exists([run])?)
}

pub(crate) fn reported_ready(db: &rusqlite::Connection, run: &str) -> Result<Vec<String>> {
    let mut stmt = db.prepare("SELECT s.service FROM service_readiness s JOIN workloads w USING(run)
        WHERE s.run=? AND w.lost=0 AND w.sandbox=s.sandbox AND w.process=s.process ORDER BY s.service")?;
    let rows = stmt.query_map([run], |row| row.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

// A companion needs the private app even when app isn't granted directly.
// Allow it to initialize, but do not publish a route to a waiting upstream.
fn gate_services(plan: &mut BTreeMap<String, Workload>, required: &[String], ready: &[String]) {
    plan.retain(|_, workload| {
        // Only the gateway checks run readiness before admitting a connection.
        if workload.gateway_only {
            return true;
        }
        let Some(svc) = &workload.service else {
            return true;
        };
        let name = svc
            .annotations()
            .get("workloads.grove/application-service")
            .map(String::as_str)
            .unwrap_or("app");
        if required.iter().any(|n| n == name) && !ready.iter().any(|n| n == name) {
            workload.service = None;
            return workload.pod.is_some();
        }
        true
    });
}

pub async fn sync(app: &App, agent: &Agent, run: &AgentRun, row: &Value) -> Result<bool> {
    let uid = run.uid().context("run uid")?;
    let selected = agent.selected().unwrap_or_default();
    let deployments = agent.deployments().unwrap_or_default();
    let specs = deployments.as_slice();
    let shared_clients = agent.clients();
    let has_gateway = crate::demand::separated()
        && selected
            .values()
            .any(|s| matches!(s.target, crate::services::Target::Agent { .. }));
    crate::identity::bind(app.db.lock().await.connection(), agent)?;
    if !agent.enabled() || (specs.is_empty() && shared_clients.is_empty() && !has_gateway) {
        return reconcile(app, &uid, BTreeMap::new()).await;
    }
    let result = async {
        let settings = agent.settings()?;
        let class = agent.runtime_class()?;
        ensure!(
            row["labels"][ISOLATION] == isolation_tag(class.as_deref()),
            "companion target isolation mismatch"
        );
        let domain = agent
            .domain()
            .context("configure the OpenShell application listener for companions")?;
        let workspace = std::env::var("WORKSPACE")?;
        let physical = row["id"].as_str().context("sandbox ID")?;
        uuid::Uuid::parse_str(physical)?;
        let pods = Api::<Pod>::default_namespaced(app.client.clone());
        let pod = pods.get(&format!("os-supervisor-{physical}")).await?;
        let (ip, port) = listener(&pod, physical)?;
        let target = format!("t-{}", agent.workload());
        target_identity(agent, run, row, &workspace)?;
        let ports = agent.application_ports()?;
        let hosts = routes(&target, &workspace, &domain, &ports).await?;
        let group = if specs.is_empty() {
            None
        } else {
            Some(Group::load(
                app.db.lock().await.connection(),
                &agent.id(),
                &uid,
            )?)
        };
        let route = Route {
            group,
            image: &agent.operator_image()?,
            workspace: &workspace,
            host: hosts.get("app").map(String::as_str).unwrap_or_default(),
            ip: &ip,
            port,
            node: settings["node"].as_str().context("missing workload node")?,
        };
        let mut plan = desired(agent, run, row, specs, &route)?;
        for (name, host) in &hosts {
            if selected
                .get(name.as_str())
                .is_some_and(|s| s.ready_on_events)
                && !runtime_ready(app.db.lock().await.connection(), &uid)?
            {
                continue;
            }
            let mut clients = Vec::new();
            if name == "app" {
                clients.extend_from_slice(shared_clients);
            }
            if has_gateway && selected.contains_key(name.as_str()) {
                clients.push(BTreeMap::from([("app".into(), "grove-gateway".into())]));
            }
            if !clients.is_empty() {
                let endpoint = Route {
                    group: None,
                    host,
                    ..route
                };
                let item = shared(
                    agent,
                    run,
                    row,
                    &endpoint,
                    &clients,
                    name,
                    ports[name.as_str()],
                )?;
                plan.insert(item.ingress.name_any(), item);
            }
        }
        let required = agent.reported_services()?;
        if !required.is_empty() {
            let ready = reported_ready(app.db.lock().await.connection(), &uid)?;
            gate_services(&mut plan, &required, &ready);
        }
        Ok::<_, anyhow::Error>(plan)
    }
    .await;
    if result.is_err() {
        remove(app, &uid).await?;
    }
    reconcile(app, &uid, result?).await
}

// A delete only starts replacement. Return true until the desired resources
// exist, including when the API still lists an object with a deletion timestamp.
async fn reconcile(app: &App, uid: &str, desired: BTreeMap<String, Workload>) -> Result<bool> {
    let mut pending = false;
    let mut failure = None;
    for name in tracked(app, uid).await? {
        if !desired.contains_key(&name) {
            match retire(app, uid, &name).await {
                Ok(wait) => pending |= wait,
                Err(e) => failure = Some(e),
            }
        }
    }
    for (name, workload) in desired {
        match apply(app, uid, &name, workload).await {
            Ok(wait) => pending |= wait,
            Err(e) => failure = Some(e),
        }
    }
    failure.map_or(Ok(pending), Err)
}

async fn apply(
    app: &App,
    uid: &str,
    name: &str,
    Workload {
        pod,
        service,
        ingress,
        egress,
        ..
    }: Workload,
) -> Result<bool> {
    app.db.lock().await.connection().execute(
        "INSERT OR IGNORE INTO companions(run,name) VALUES(?,?)",
        [uid, name],
    )?;
    let pods = Api::<Pod>::default_namespaced(app.client.clone());
    let services = Api::<Service>::default_namespaced(app.client.clone());
    let policies = Api::<NetworkPolicy>::default_namespaced(app.client.clone());
    for policy in egress.into_iter().chain([ingress]) {
        if let Some(existing) = policies.get_opt(&policy.name_any()).await? {
            owned(&existing, uid)?;
            if existing.metadata.deletion_timestamp.is_some() {
                return Ok(true);
            }
            if existing.spec != policy.spec {
                retire(app, uid, name).await?;
                return Ok(true);
            }
        } else {
            policies.create(&PostParams::default(), &policy).await?;
        }
    }
    let current = pods.get_opt(name).await?;
    let svc = services.get_opt(name).await?;
    let config = "workloads.grove/config";
    if let Some(s) = svc.as_ref() {
        let params = owned(s, uid)?;
        if s.metadata.deletion_timestamp.is_some() {
            return Ok(true);
        }
        if service
            .as_ref()
            .is_none_or(|d| d.annotations().get(config) != s.annotations().get(config))
        {
            services.delete(name, &params).await?;
            return Ok(true);
        }
    }
    if let Some(pod) = pod {
        if let Some(p) = current {
            let params = owned(&p, uid)?;
            if p.metadata.deletion_timestamp.is_some() {
                return Ok(true);
            }
            if p.annotations().get(config) != pod.annotations().get(config)
                || matches!(
                    p.status.as_ref().and_then(|v| v.phase.as_deref()),
                    Some("Failed" | "Succeeded")
                )
            {
                pods.delete(name, &params).await?;
                return Ok(true);
            }
        } else {
            pods.create(&PostParams::default(), &pod).await?;
        }
    }
    if let (None, Some(s)) = (svc, service) {
        services.create(&PostParams::default(), &s).await?;
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn route(agent: &Agent) -> Route<'static> {
        Route {
            group: Some(Group::fixture(&agent.id(), "root")),
            image: "operator",
            workspace: "ours",
            host: "agent.apps.test",
            ip: "10.0.0.1",
            port: 9443,
            node: "workload-host",
        }
    }

    fn fixture(agent: &Agent) -> (AgentRun, Value, Vec<Companion>) {
        let mut run = AgentRun::new(
            "run",
            AgentRunSpec::new(Invocation::named(agent.id(), "test".into())),
        );
        run.metadata.uid = Some("root".into());
        let row = json!({"name":format!("t-{}",agent.workload()),"id":"sandbox","main_process_instance_id":"process","workspace":"ours","phase":"Ready",
            "labels":{("agents.grove/agent"):agent.id(),("runtime.grove/run"):"root"}});
        let specs=serde_json::from_value(json!([
            {"name":"kicker","image":"registry/kicker:1"},
            {"name":"listener","image":"registry/listener:1","options":{"mode":"interactive"},
            "configRef":"listener-config","secretRef":"listener-auth","ports":[{"name":"client","port":443,"targetPort":8443}]}
        ])).unwrap();
        (run, row, specs)
    }

    #[test]
    fn routes_match_application_name_port_and_dedicated_supervisor() -> Result<()> {
        let page = json!({"services":[{"service":"","target_port":4500,"sandbox":"a","workspace":"ws","application_url":"https://agent.apps.test/","gateway_url":"https://g.test/"}]});
        let parse = |p: &Value| {
            application_hosts(
                p,
                "a",
                "ws",
                "apps.test",
                &BTreeMap::from([("app", 4500), ("dashboard", 8080)]),
            )
        };
        assert_eq!(parse(&page)?["app"], "agent.apps.test");
        let mut named = page.clone();
        named["services"].as_array_mut().unwrap().insert(0,json!({"service":"dashboard","target_port":8080,"sandbox":"a","workspace":"ws","application_url":"https://dash.apps.test/"}));
        assert_eq!(parse(&named)?["dashboard"], "dash.apps.test");
        for (key, value) in [
            ("service", json!("app")),
            ("service", json!("")),
            ("target_port", json!(4500)),
            ("application_url", json!("https://agent.apps.test/")),
        ] {
            let mut bad = named.clone();
            bad["services"][0][key] = value;
            assert!(parse(&bad).is_err());
        }
        named["next_page_token"] = json!("more");
        assert!(parse(&named).is_err());
        for (field, v) in [
            ("sandbox", json!("b")),
            ("workspace", json!("other")),
            ("service", json!("admin")),
            ("target_port", json!(4501)),
            ("application_url", json!("https://agent.apps.test.bad/")),
            ("application_url", json!("http://agent.apps.test/")),
            ("application_url", Value::Null),
        ] {
            let mut bad = page.clone();
            bad["services"][0][field] = v;
            assert!(parse(&bad).is_err());
        }
        let mut pod: Pod = serde_json::from_value(
            json!({"metadata":{"labels":{"openshell.ai/boundary-role":"supervisor","openshell.ai/boundary-pair":"id","openshell.ai/sandbox-id":"id"}},
            "spec":{"containers":[{"name":"supervisor","ports":[{"name":"app","containerPort":9443}]}]},
            "status":{"podIP":"10.0.0.2"}}),
        )?;
        assert_eq!(listener(&pod, "id")?, ("10.0.0.2".into(), 9443));
        assert!(listener(&pod, "different").is_err());
        pod.labels_mut().remove("openshell.ai/boundary-pair");
        assert!(listener(&pod, "id").is_err());
        Ok(())
    }

    #[tokio::test]
    async fn only_gateway_routes_survive_readiness_changes() -> Result<()> {
        let (app, objects, _) = crate::tests::fixture().await;
        let mut agent = app.agents.get("shepherd").await?;
        agent.spec.services = vec!["app".into()];
        let mut config = crate::revision::Launch::resolve(&agent)?;
        config.catalog.get_mut("app").unwrap().readiness = crate::services::Readiness::Reported;
        agent.spec.pinned = Some(Box::new(config));
        let (run, row, _) = fixture(&agent);
        let name = crate::services::application_name(&agent.id(), "app");
        let mut clients = vec![BTreeMap::from([("app".into(), "grove-gateway".into())])];
        for ready in [vec![], vec!["app".into()], vec![]] {
            let mut plan = BTreeMap::from([(
                name.clone(),
                shared(&agent, &run, &row, &route(&agent), &clients, "app", 4500)?,
            )]);
            gate_services(&mut plan, &["app".into()], &ready);
            reconcile(&app, "root", plan).await?;
            let state = objects.lock().await;
            assert_eq!(
                state[&format!("services/{name}")]["spec"]["ports"][0]["name"],
                "app"
            );
            assert!(state.contains_key(&format!("networkpolicies/{name}")));
        }
        clients.push(BTreeMap::from([("app".into(), "other".into())]));
        let mut plan = BTreeMap::from([(
            name,
            shared(&agent, &run, &row, &route(&agent), &clients, "app", 4500)?,
        )]);
        gate_services(&mut plan, &["app".into()], &[]);
        assert!(plan.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn readiness_controls_only_the_dependent_services() -> Result<()> {
        let (app, objects, _) = crate::tests::fixture().await;
        let agent = app.agents.get("shepherd").await?;
        let (run, row, specs) = fixture(&agent);
        let clients = [BTreeMap::from([("app".into(), "shared".into())])];
        let app_name = crate::services::application_name(&agent.id(), "app");
        let viewer = crate::services::application_name(&agent.id(), "viewer");
        let companion = key("grove-", &format!("{}/listener", agent.id()));
        for available in [false, true, false, true] {
            let mut plan = desired(&agent, &run, &row, &specs[1..], &route(&agent))?;
            for (name, service, port) in [(&app_name, "app", 4500), (&viewer, "viewer", 8123)] {
                plan.insert(
                    name.clone(),
                    shared(&agent, &run, &row, &route(&agent), &clients, service, port)?,
                );
            }
            let ready = if available {
                vec!["app".into()]
            } else {
                vec![]
            };
            gate_services(&mut plan, &["app".into()], &ready);
            reconcile(&app, "root", plan).await?;
            let state = objects.lock().await;
            assert!(state.contains_key(&format!("services/{viewer}")));
            assert!(state.contains_key(&format!("pods/{companion}")));
            if available {
                assert_eq!(
                    state[&format!("services/{app_name}")]["spec"]["ports"][0]["name"],
                    "app"
                );
            }
            for key in [&app_name, &companion] {
                assert_eq!(
                    state.contains_key(&format!("services/{key}")),
                    available,
                    "{key}"
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn shared_route_follows_supervisor_without_launching_a_pod() -> Result<()> {
        let (app, objects, _) = crate::tests::fixture().await;
        let agent = app.agents.get("shepherd").await?;
        let (run, mut row, _) = fixture(&agent);
        let clients = [BTreeMap::from([("app".into(), "shared".into())])];
        let name = format!("grove-app-{}", agent.id());
        let render = |row: &Value| -> Result<_> {
            Ok(BTreeMap::from([(
                name.clone(),
                shared(&agent, &run, row, &route(&agent), &clients, "app", 4500)?,
            )]))
        };
        assert!(shared(
            &agent,
            &run,
            &row,
            &route(&agent),
            &[BTreeMap::new()],
            "app",
            4500
        )
        .is_err());
        for physical in ["first", "second"] {
            row["id"] = json!(physical);
            for _ in 0..2 {
                reconcile(&app, "root", render(&row)?).await?;
            }
            let state = objects.lock().await;
            assert!(!state.contains_key(&format!("pods/{name}")));
            assert!(!state.contains_key(&format!("networkpolicies/{name}-egress")));
            let svc = &state[&format!("services/{name}")];
            let policy = &state[&format!("networkpolicies/{name}")]["spec"];
            assert_eq!(
                svc["spec"]["selector"],
                policy["podSelector"]["matchLabels"]
            );
            assert_eq!(svc["spec"]["selector"]["openshell.ai/sandbox-id"], physical);
            assert_eq!(
                svc["metadata"]["annotations"]["workloads.grove/application-host"],
                "agent.apps.test"
            );
            assert_eq!(
                policy["ingress"][0]["from"][0]["podSelector"]["matchLabels"],
                json!(clients[0])
            );
        }
        row["labels"]["runtime.grove/run"] = json!("other");
        assert!(render(&row).is_err());
        remove(&app, "root").await?;
        assert!(!objects
            .lock()
            .await
            .contains_key(&format!("services/{name}")));
        Ok(())
    }

    #[tokio::test]
    async fn replacement_retires_old_pod_and_policy_before_rebinding() -> Result<()> {
        let (app, objects, _) = crate::tests::fixture().await;
        let agent = app.agents.get("shepherd").await?;
        let (run, mut row, specs) = fixture(&agent);
        let name = key("grove-", &format!("{}/listener", agent.id()));
        let pn = format!("pods/{name}");
        let nn = format!("networkpolicies/{name}");
        let render = |r: &Value| desired(&agent, &run, r, &specs[1..], &route(&agent));
        reconcile(&app, "root", render(&row)?).await?;
        for field in ["main_process_instance_id", "id"] {
            let old = objects.lock().await[&pn].clone();
            row[field] = json!("replacement");
            reconcile(&app, "root", render(&row)?).await?;
            assert!(!objects.lock().await.contains_key(&pn));
            assert!(!objects.lock().await.contains_key(&nn));
            assert!(!objects.lock().await.contains_key(&format!("{nn}-egress")));
            reconcile(&app, "root", render(&row)?).await?;
            let state = objects.lock().await;
            let policy = &state[&nn]["spec"];
            let outbound = &state[&format!("{nn}-egress")]["spec"];
            assert_eq!(
                outbound["podSelector"]["matchLabels"],
                state[&pn]["metadata"]["labels"]
            );
            assert_eq!(outbound["policyTypes"], json!(["Egress"]));
            assert_eq!(
                outbound["egress"],
                json!([{"to":[{"podSelector":policy["podSelector"]}],"ports":[{"port":9443,"protocol":"TCP"}]}])
            );
            let allowed = &policy["ingress"][0]["from"][0]["podSelector"]["matchLabels"];
            assert_ne!(allowed, &old["metadata"]["labels"]);
            assert_eq!(allowed, &state[&pn]["metadata"]["labels"]);
            assert_eq!(
                policy["podSelector"]["matchLabels"]["openshell.ai/sandbox-id"],
                row["id"]
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn secure_agent_keeps_companions_on_the_cluster_default() -> Result<()> {
        let (app, _, _) = crate::tests::fixture().await;
        let mut agent = app.agents.get("shepherd").await?;
        let (run, mut row, specs) = fixture(&agent);
        agent.spec.secure = Some(false);
        let standard = desired(&agent, &run, &row, &specs, &route(&agent))?;
        agent.spec.secure = Some(true);
        row["labels"][ISOLATION] = json!(isolation_tag(Some("vm-test")));
        let secure = desired(&agent, &run, &row, &specs, &route(&agent))?;
        assert_eq!(secure.len(), 2);
        for Workload { pod, .. } in secure.values() {
            let spec = pod.as_ref().unwrap().spec.as_ref().unwrap();
            assert!(spec.runtime_class_name.is_none());
            assert_eq!(spec.containers.len(), 1);
        }
        assert_eq!(standard, secure);
        Ok(())
    }

    #[tokio::test]
    async fn independent_companions_share_only_the_target() -> Result<()> {
        let (app, objects, _) = crate::tests::fixture().await;
        let agent = app.agents.get("shepherd").await?;
        let (run, row, mut specs) = fixture(&agent);
        let render = |s: &[Companion]| desired(&agent, &run, &row, s, &route(&agent));
        let plan = render(&specs)?;
        let kicker = key("grove-", &format!("{}/kicker", agent.id()));
        let listener = key("grove-", &format!("{}/listener", agent.id()));
        let k = json!(plan[&kicker].pod);
        let l = json!(plan[&listener].pod);
        for (pod, member) in [(&k, "kicker"), (&l, "listener")] {
            let spec = &pod["spec"];
            let side = &spec["containers"][0];
            assert_eq!(
                spec["nodeSelector"]["kubernetes.io/hostname"],
                "workload-host"
            );
            assert_eq!(spec["automountServiceAccountToken"], false);
            assert!(side.get("command").is_none());
            let env = side["env"].as_array().unwrap();
            for (name, value) in
                Group::fixture(&agent.id(), "root").environment(Member::Companion(member))
            {
                let values: Vec<_> = env
                    .iter()
                    .filter(|v| v["name"] == name)
                    .map(|v| v["value"].as_str().unwrap())
                    .collect();
                assert_eq!(values, [value.as_str()]);
            }
            assert!(!side["volumeMounts"].to_string().contains("tls"));
            assert_eq!(side["volumeMounts"][0]["readOnly"], true);
            assert_eq!(spec["containers"].as_array().unwrap().len(), 1);
            assert_eq!(spec["hostAliases"][0]["ip"], "10.0.0.1");
            assert_eq!(side["env"][0]["value"], "wss://agent.apps.test:9443/");
            assert!(!spec.to_string().contains("openshell-client-tls"));
        }
        let policy = json!(&plan[&listener].ingress)["spec"].clone();
        assert_eq!(
            policy["podSelector"]["matchLabels"]["openshell.ai/sandbox-id"],
            "sandbox"
        );
        assert_eq!(
            policy["ingress"][0]["from"][0]["podSelector"]["matchLabels"],
            l["metadata"]["labels"]
        );
        assert_eq!(policy["ingress"][0]["ports"][0]["port"], 9443);
        assert_eq!(k["spec"]["containers"][0]["image"], "registry/kicker:1");
        assert!(!k.to_string().contains("listener-auth"));
        assert_eq!(
            k["spec"]["containers"][0]["volumeMounts"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            l["spec"]["containers"][0]["volumeMounts"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        assert!(l["spec"].get("serviceAccountName").is_none());
        let mut scoped = specs.clone();
        scoped[1].kubernetes_api = true;
        let resources = render(&scoped)?;
        let scoped_pod = json!(resources[&listener].pod);
        assert_eq!(
            scoped_pod["metadata"]["labels"]["workloads.grove/kubernetes-api"],
            "true"
        );
        assert!(l["metadata"]["labels"]
            .get("workloads.grove/kubernetes-api")
            .is_none());
        let pod = &scoped_pod["spec"];
        assert_eq!(
            pod["serviceAccountName"],
            format!("companion-{}.listener", agent.id())
        );
        assert_eq!(pod["automountServiceAccountToken"], false);

        assert!(pod["containers"][0]["volumeMounts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["name"] == "api" && m["readOnly"] == true));
        assert_eq!(json!(resources[&kicker].pod), k);
        assert!(plan[&kicker].service.is_none());
        let service = json!(plan[&listener].service);
        assert_eq!(service["spec"]["selector"], l["metadata"]["labels"]);
        assert_ne!(service["spec"]["selector"], k["metadata"]["labels"]);
        assert_eq!(service["spec"]["ports"][0]["targetPort"], 8443);
        reconcile(&app, "root", plan).await?;
        let pk = format!("pods/{kicker}");
        let pl = format!("pods/{listener}");
        let sl = format!("services/{listener}");
        let original = objects.lock().await[&pk]["metadata"]["uid"].clone();
        assert!(!objects
            .lock()
            .await
            .contains_key(&format!("services/{kicker}")));
        specs[1].ports[0].port = 8080;
        for _ in 0..2 {
            reconcile(&app, "root", render(&specs)?).await?;
        }
        assert_eq!(objects.lock().await[&sl]["spec"]["ports"][0]["port"], 8080);
        specs[1].image = "registry/listener:2".into();
        // A pure image rollout has no Agent or sandbox event after deletion.
        assert!(reconcile(&app, "root", render(&specs)?).await?);
        assert!(!objects.lock().await.contains_key(&pl));
        assert!(!reconcile(&app, "root", render(&specs)?).await?);
        assert_eq!(
            objects.lock().await[&pl]["spec"]["containers"][0]["image"],
            "registry/listener:2"
        );
        specs[1].ports.clear();
        for _ in 0..3 {
            reconcile(&app, "root", render(&specs)?).await?;
        }
        assert!(!objects.lock().await.contains_key(&sl));
        assert_eq!(
            objects.lock().await[&pl]["spec"]["containers"][0]["image"],
            "registry/listener:2"
        );
        reconcile(&app, "root", render(&specs[..1])?).await?;
        assert!(!objects.lock().await.contains_key(&pl));
        assert_eq!(objects.lock().await[&pk]["metadata"]["uid"], original);
        objects.lock().await.get_mut(&pk).unwrap()["metadata"]["ownerReferences"][0]["uid"] =
            json!("another");
        assert!(remove(&app, "root").await.is_err());
        assert!(objects.lock().await.contains_key(&pk));
        objects.lock().await.get_mut(&pk).unwrap()["metadata"]["ownerReferences"][0]["uid"] =
            json!("root");
        objects.lock().await.get_mut(&pk).unwrap()["metadata"]["deletionTimestamp"] =
            json!("2026-12-25T12:00:00Z");
        remove(&app, "root").await?;
        assert_eq!(tracked(&app, "root").await?, [kicker]);
        assert!(objects.lock().await.remove(&pk).is_some());
        remove(&app, "root").await?;
        assert!(tracked(&app, "root").await?.is_empty());
        assert!(!objects
            .lock()
            .await
            .keys()
            .any(|k| k.starts_with("networkpolicies/")));
        assert!(!objects.lock().await.contains_key(&pk));
        Ok(())
    }

    #[tokio::test]
    async fn invalid_target_or_mount_denies_the_whole_plan() -> Result<()> {
        let (app, _, _) = crate::tests::fixture().await;
        let agent = app.agents.get("shepherd").await?;
        let (run, row, mut specs) = fixture(&agent);
        let render = |r: &Value, s: &[Companion]| desired(&agent, &run, r, s, &route(&agent));
        for field in [
            "name",
            "workspace",
            "phase",
            "labels",
            "id",
            "main_process_instance_id",
        ] {
            let mut bad = row.clone();
            bad[field] = Value::Null;
            assert!(render(&bad, &specs).is_err());
        }
        for label in ["agents.grove/agent", "runtime.grove/run"] {
            let mut bad = row.clone();
            bad["labels"][label] = json!("other");
            assert!(render(&bad, &specs).is_err());
        }
        assert!(render(&row, &[specs[0].clone(), specs[0].clone()]).is_err());
        let port = specs[1].ports[0].clone();
        specs[1].ports.push(port);
        assert!(render(&row, &specs).is_err());
        specs[1].ports.clear();
        specs[1].secret_ref = Some("openshell-client-tls".into());
        assert!(render(&row, &specs).is_err());
        Ok(())
    }
}

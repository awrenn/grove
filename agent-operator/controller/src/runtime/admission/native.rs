//! A dedicated supervisor is the only endpoint. Never expose a workload Pod.
use super::*;
use k8s_openapi::api::core::v1::Service;
use std::collections::BTreeMap;

const MANAGED: &str = "runtime.grove/mcp-peer";
fn selector(id: &str) -> Value {
    json!({"openshell.ai/boundary-role":"supervisor","openshell.ai/sandbox-id":id})
}
fn rules(owner: &str, metrics: bool) -> Value {
    let mut sources = vec![json!({"podSelector":{"matchLabels":selector(owner)}})];
    if metrics {
        sources.push(json!({"podSelector":{"matchLabels":{"app":"agent-operator"}}}));
    }
    json!([{"from":sources,"ports":[{"protocol":"TCP","port":direct::PORT}]}])
}
fn key(id: &str) -> String {
    format!("grove-mcp-{id}")
}

async fn set_rules(api: &Api<NetworkPolicy>, policy: &NetworkPolicy, ingress: Value) -> Result<()> {
    let spec = json!(policy.spec);
    let peer = policy.labels().get(MANAGED).context("missing MCP peer")?;
    ensure!(
        policy.name_any() == key(peer)
            && spec["podSelector"] == json!({"matchLabels":selector(peer)})
            && spec["policyTypes"] == json!(["Ingress"]),
        "foreign MCP policy"
    );
    if spec["ingress"] != ingress && !(spec["ingress"].is_null() && ingress == json!([])) {
        let result=api.patch(&key(peer),&PatchParams::default(),&Patch::Merge(json!({
            "metadata":{"resourceVersion":policy.resource_version().context("missing policy version")?},
            "spec":{"ingress":ingress}
        }))).await;
        match result {
            // The Sandbox owner can be collected between GET and PATCH.
            Err(kube::Error::Api(e)) if e.code == 404 && ingress == json!([]) => (),
            other => {
                other?;
            }
        }
    }
    Ok(())
}

pub(in crate::runtime) async fn revoke(client: &Client, peer: &str) -> Result<()> {
    let api = Api::<NetworkPolicy>::default_namespaced(client.clone());
    if let Some(policy) = api.get_opt(&key(peer)).await? {
        set_rules(&api, &policy, json!([])).await?;
    }
    Ok(())
}

// A ClusterIP reserves the name while the supervisor starts. Only publish()
// may open ingress, after verification of the live pair and its revision.
pub(super) async fn prepare(
    client: &Client,
    cfg: &Value,
    owner: &Value,
    peer: &Value,
) -> Result<(String, NetworkPolicy)> {
    let (mut host, port) = direct::resolve(cfg, owner)?;
    if direct::site(peer) {
        ensure!(direct::split(owner), "unrequested MCP peer");
        host = direct::site_endpoint(cfg, field(&owner["labels"], RUN)?)?;
    }
    let service = host.split_once('.').context("MCP host")?.0;
    let target = field(peer, "name")?;
    let workspace = field(cfg, "workspace")?;
    let uid = field(owner, "id")?;
    let id = field(peer, "id")?;
    ensure!(
        port == direct::PORT
            && uid != id
            && Uuid::parse_str(id)?.to_string() == id
            && peer["labels"][direct::LABEL] == owner["labels"][RUN]
            && peer["labels"][OWNER] == uid
            && direct::name(peer, Uuid::parse_str(uid)?)? == target,
        "wrong MCP sandbox"
    );
    let sandbox = format!("{workspace}--{target}");
    let meta = sandboxes(client.clone()).get_metadata(&sandbox).await?;
    ensure!(
        meta.metadata.deletion_timestamp.is_none()
            && meta
                .labels()
                .get("openshell.ai/sandbox-id")
                .map(String::as_str)
                == Some(id),
        "replaced MCP sandbox"
    );
    let refs = json!([{"apiVersion":"agents.x-k8s.io/v1beta1","kind":"Sandbox","name":sandbox,"uid":meta.uid().context("missing Sandbox UID")?}]);
    let metadata = |name: &str| json!({"name":name,"labels":{(MANAGED):id},"ownerReferences":refs});
    let policies = Api::<NetworkPolicy>::default_namespaced(client.clone());
    let policy=match policies.get_opt(&key(id)).await? {
        Some(policy)=>policy,
        None=>policies.create(&PostParams::default(),&serde_json::from_value(json!({
            "metadata":metadata(&key(id)),"spec":{"podSelector":{"matchLabels":selector(id)},"policyTypes":["Ingress"],"ingress":[]}
        }))?).await?,
    };
    ensure!(
        policy.metadata.deletion_timestamp.is_none()
            && json!(policy.metadata.owner_references) == refs
            && policy.labels().get(MANAGED).map(String::as_str) == Some(id)
            && json!(policy.spec)["podSelector"] == json!({"matchLabels":selector(id)}),
        "foreign MCP policy"
    );
    let services = Api::<Service>::default_namespaced(client.clone());
    let svc=match services.get_opt(service).await? {
        Some(s)=>s,
        None=>services.create(&PostParams::default(),&serde_json::from_value(json!({
            "metadata":metadata(service),"spec":{"selector":selector(id),"ports":[{"name":"https","port":port,"targetPort":"app","protocol":"TCP"}]}
        }))?).await?,
    };
    let spec = json!(svc.spec);
    ensure!(
        svc.metadata.deletion_timestamp.is_none()
            && svc.labels().get(MANAGED).map(String::as_str) == Some(id)
            && json!(svc.metadata.owner_references) == refs
            && spec["selector"] == selector(id)
            && spec["type"] == "ClusterIP"
            && spec["externalIPs"].is_null()
            && spec["ports"]
                == json!([{"name":"https","port":port,"targetPort":"app","protocol":"TCP"}]),
        "foreign MCP service"
    );
    Ok((host, policy))
}

pub(super) async fn publish(app: &App, cfg: &Value, owner: &Value, peer: &Value) -> Result<String> {
    let client = &app.client;
    let (host, policy) = prepare(client, cfg, owner, peer).await?;
    let uid = field(owner, "id")?;
    let target = field(peer, "name")?;
    let workspace = field(cfg, "workspace")?;
    let policies = Api::<NetworkPolicy>::default_namespaced(client.clone());
    let hosts = crate::companions::routes(
        target,
        workspace,
        field(cfg, "directMcpDomain")?,
        &BTreeMap::from([("app", 8787)]),
    )
    .await?;
    ensure!(
        hosts.get("app") == Some(&host),
        "unexpected OpenShell MCP hostname"
    );

    ensure!(
        pairs::authorize(app, owner, true).await?,
        "retired tools owner"
    );
    set_rules(&policies, &policy, rules(uid, !cfg["metrics"].is_null())).await?;
    Ok(host)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn pending_service_is_reserved_after_deny_and_only_for_matching_peer() -> Result<()> {
        use axum::{
            body::{to_bytes, Body},
            http::{Request, Response},
        };
        let run = Uuid::new_v4().to_string();
        let uid = Uuid::new_v4().to_string();
        let id = Uuid::new_v4().to_string();
        let cfg = json!({"workspace":"lab","directMcpDomain":"test.svc.cluster.local"});
        let owner = json!({"id":uid,"phase":"Starting","labels":{(RUN):run,(direct::LABEL):run,(direct::SITE):"enabled"}});
        let peer = json!({"id":id,"name":direct::site_peer(&run)?,"phase":"Pending",
            "labels":{(OWNER):uid,(direct::LABEL):run,(direct::SITE):"peer"}});

        let meta = json!({"apiVersion":"meta.k8s.io/v1","kind":"PartialObjectMetadata","metadata":{
            "uid":"physical","labels":{"openshell.ai/sandbox-id":id}}});
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let client = Client::new(
            tower::service_fn(move |req: Request<kube::client::Body>| {
                let (tx, meta) = (tx.clone(), meta.clone());
                async move {
                    let path = req.uri().path().to_string();
                    let mut response = Response::builder();
                    let body = match req.method().as_str() {
                        "GET" if path.contains("/sandboxes/") => meta,
                        "GET" => {
                            response = response.status(404);
                            json!({"code":404,"reason":"NotFound","status":"Failure","message":"absent"})
                        }
                        "POST" => {
                            let mut obj: Value = serde_json::from_slice(
                                &to_bytes(Body::new(req.into_body()), 8192).await?,
                            )?;
                            if path.ends_with("/services") {
                                obj["spec"]["type"] = json!("ClusterIP");
                            }
                            tx.send(obj.clone()).unwrap();
                            obj
                        }
                        _ => panic!("reservation cannot grant ingress"),
                    };
                    Ok::<_, anyhow::Error>(response.body(Body::from(body.to_string()))?)
                }
            }),
            "test",
        );
        let (host, _) = prepare(&client, &cfg, &owner, &peer).await?;
        assert_eq!(host, direct::site_endpoint(&cfg, &run)?);
        let policy = rx.try_recv()?;
        let service = rx.try_recv()?;
        assert_eq!(policy["spec"]["ingress"], json!([]));
        assert_eq!(policy["spec"]["podSelector"]["matchLabels"], selector(&id));
        assert_eq!(service["spec"]["selector"], selector(&id));
        assert_eq!(service["metadata"]["ownerReferences"][0]["uid"], "physical");
        let mut replaced = peer.clone();
        replaced["id"] = json!(Uuid::new_v4().to_string());
        assert!(prepare(&client, &cfg, &owner, &replaced).await.is_err());
        assert!(rx.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn cleanup_accepts_collection_race_but_propagates_conflict() -> Result<()> {
        use axum::{
            body::{to_bytes, Body},
            http::{Request, Response},
        };
        for status in [404, 409] {
            let peer = Uuid::new_v4().to_string();
            let policy = json!({"metadata":{"name":key(&peer),"resourceVersion":"9","labels":{MANAGED:&peer}},
                "spec":{"podSelector":{"matchLabels":selector(&peer)},"policyTypes":["Ingress"],"ingress":rules("owner",false)}});
            let client = Client::new(
                tower::service_fn(move |req: Request<kube::client::Body>| {
                    let policy = policy.clone();
                    async move {
                        let response = Response::builder();
                        if req.method() == "GET" {
                            return Ok::<_, anyhow::Error>(
                                response.body(Body::from(policy.to_string()))?,
                            );
                        }
                        assert_eq!(req.method(), "PATCH");
                        let body: Value = serde_json::from_slice(
                            &to_bytes(Body::new(req.into_body()), 8192).await?,
                        )?;
                        assert_eq!(
                            body,
                            json!({"metadata":{"resourceVersion":"9"},"spec":{"ingress":[]}})
                        );
                        let error = json!({"code":status,"reason":"changed","status":"Failure","message":"changed"});
                        Ok(response
                            .status(status)
                            .body(Body::from(error.to_string()))?)
                    }
                }),
                "test",
            );
            assert_eq!(revoke(&client, &peer).await.is_ok(), status == 404);
        }
        Ok(())
    }

    #[test]
    fn only_paired_supervisor_matches() {
        let owner = Uuid::new_v4().to_string();
        let other = Uuid::new_v4().to_string();
        let policy = rules(&owner, false);
        let matches = |labels: Value| {
            policy[0]["from"].as_array().unwrap().iter().any(|s| {
                s["podSelector"]["matchLabels"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .all(|(k, v)| labels[k] == *v)
            })
        };
        assert!(matches(selector(&owner)));
        assert!(!matches(selector(&other)));
        assert!(!matches(
            json!({"openshell.ai/boundary-role":"workload","openshell.ai/sandbox-id":owner})
        ));
        assert!(!matches(json!({"app":"agent-operator"})));
        assert_eq!(policy[0]["ports"], json!([{"protocol":"TCP","port":9443}]));
    }
}

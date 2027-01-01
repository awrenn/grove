//! Admission reads one AgentTrust and fences the named account watch. No
//! operator credentials or RPCs are involved in opening or holding sockets.
use super::*;
use crate::demand::{fenced, Guard};
use crate::resources::AgentTrust;
use agent_operator::coordination::route_ok;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use k8s_openapi::api::core::v1::ConfigMap;
use kube::Client;
use ring::signature::{UnparsedPublicKey, ED25519};

#[derive(Debug)]
struct PendingService {
    run: String,
    version: String,
}
impl std::fmt::Display for PendingService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("waiting for service readiness")
    }
}

fn require_report(
    service: &str,
    status: &crate::resources::Status,
    run: &str,
    version: Option<&str>,
) -> Result<()> {
    if !crate::snapshot::fresh(status.last_reported_at.as_deref(), crate::reconcile::now())
        || !status
            .ready_services
            .iter()
            .flatten()
            .any(|name| name == service)
    {
        return Err(anyhow::Error::msg(PendingService {
            run: run.to_owned(),
            version: version.context("missing run version")?.to_owned(),
        }));
    }
    Ok(())
}

fn field<'a>(v: &'a Value, name: &str) -> Result<&'a str> {
    v[name]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("missing field")
}

fn trust_name(token: &str) -> Result<String> {
    ensure!(token.len() <= 8192, "oversize");
    let raw = token.split('.').nth(1).context("claims")?;
    let claims: Value = serde_json::from_slice(&B64.decode(raw)?)?;
    let uid = field(&claims, "agent_uid")?;
    ensure!(
        uuid::Uuid::parse_str(uid)?.to_string() == uid,
        "invalid trust name"
    );
    Ok(uid.into())
}

fn verify(token: &str, trust: &AgentTrust) -> Result<Value> {
    ensure!(token.len() <= 8192, "oversize");
    let (input, sig) = token.rsplit_once('.').context("signature")?;
    let (h, c) = input.split_once('.').context("claims")?;
    let header: Value = serde_json::from_slice(&B64.decode(h)?)?;
    let claims: Value = serde_json::from_slice(&B64.decode(c)?)?;
    let uid = field(&claims, "agent_uid")?;
    let kid = field(&header, "kid")?;
    ensure!(
        header == json!({"typ":"grove-agent+jwt","alg":"EdDSA","kid":kid}),
        "wrong token type"
    );
    ensure!(
        crate::human::trust::owned(trust, uid, field(&claims, "agent")?),
        "wrong trust owner"
    );
    let jwk = trust
        .spec
        .keys
        .iter()
        .find(|k| k.kid == kid)
        .context("unknown signer")?;
    ensure!(
        jwk.kty == "OKP"
            && jwk.crv == "Ed25519"
            && jwk.alg == "EdDSA"
            && jwk.usage == "sig"
            && jwk.expires_at.is_none_or(|t| t > now()),
        "wrong or expired key"
    );
    UnparsedPublicKey::new(&ED25519, B64.decode(&jwk.x)?)
        .verify(input.as_bytes(), &B64.decode(sig)?)
        .map_err(|_| anyhow::anyhow!("invalid signature"))?;
    let iat = claims["iat"].as_i64().context("missing iat")?;
    let exp = claims["exp"].as_i64().context("missing exp")?;
    let sub = field(&claims, "sub")?;
    let jti = field(&claims, "jti")?;
    ensure!(
        claims["iss"] == "grove"
            && claims["aud"] == "grove-agent"
            && sub.starts_with("human:")
            && iat <= now() + 5
            && exp > iat
            && exp <= iat.saturating_add(tokens::TTL)
            && exp > now(),
        "wrong audience or lifetime"
    );
    ensure!(!trust.spec.revoked.contains_key(jti), "revoked");
    Ok(claims)
}

#[derive(Clone)]
struct Gateway {
    client: Client,
    ready: readiness::Readiness,
    disconnects: disconnect::Disconnects,
}
impl Gateway {
    fn new(client: Client) -> Self {
        Self {
            client,
            ready: readiness::Readiness::new(),
            disconnects: Default::default(),
        }
    }
    async fn authorize(&self, token: &str) -> Result<Value> {
        let name = trust_name(token)?;
        let trust = Api::<AgentTrust>::default_namespaced(self.client.clone())
            .get(&name)
            .await?;
        let c = verify(token, &trust)?;
        let cm = Api::<ConfigMap>::default_namespaced(self.client.clone())
            .get_metadata("grove-account-revisions")
            .await?;
        ensure!(
            cm.metadata.deletion_timestamp.is_none(),
            "account directory deleting"
        );
        let version = cm.resource_version().context("missing account version")?;
        let revision = self.disconnects.revision(field(&c, "sub")?, &version)?;
        ensure!(c["grant"]["accountRevision"] == revision, "revoked account");
        let uid = field(&c, "agent_uid")?;
        let a = Api::<Agent>::default_namespaced(self.client.clone())
            .get(field(&c, "agent")?)
            .await?;
        let a = crate::revision::serving(self.client.clone(), a).await?;
        ensure!(a.enabled() && a.id() == uid, "inactive agent");
        let service = field(&c, "service")?;
        let spec = *a.selected()?.get(service).context("not selected")?;
        let grant = &c["grant"];
        let b = Api::<GroveRoleBinding>::default_namespaced(self.client.clone())
            .get(field(grant, "binding")?)
            .await?;
        ensure!(
            b.metadata.deletion_timestamp.is_none()
                && b.resource_version().as_deref() == Some(field(grant, "revision")?)
                && b.spec.role == spec.access
                && grant["role"] == spec.access
                && b.spec
                    .selector
                    .match_labels
                    .iter()
                    .all(|(k, v)| a.labels().get(k) == Some(v)),
            "binding changed"
        );
        if !grant["group"].is_null() {
            let group = &grant["group"];
            let g = Api::<GroveGroup>::default_namespaced(self.client.clone())
                .get(field(group, "name")?)
                .await?;
            ensure!(
                g.metadata.deletion_timestamp.is_none()
                    && g.resource_version().as_deref() == Some(field(group, "revision")?),
                "group changed"
            );
        }
        Ok(c)
    }
    async fn plan(&self, c: &Value) -> Result<Plan> {
        let uid = field(c, "agent_uid")?;
        let service = field(c, "service")?;
        let a = Api::<Agent>::default_namespaced(self.client.clone())
            .get(field(c, "agent")?)
            .await?;
        ensure!(a.id() == uid, "agent replaced");
        let a = crate::revision::serving(self.client.clone(), a).await?;
        let active = a.status.as_ref().context("missing active run")?;
        let definition = *a.selected()?.get(service).context("service unavailable")?;
        ensure!(
            a.enabled() && c["grant"]["role"] == definition.access,
            "service changed"
        );
        let name = match &definition.target {
            Target::Agent { .. } => crate::services::application_name(uid, service),
            Target::Companion { .. } => key("grove-", &format!("{uid}/{service}")),
        };
        let svc = Api::<Service>::default_namespaced(self.client.clone())
            .get(&name)
            .await?;
        let run = owner(&svc)?;
        let owner_name = svc
            .owner_references()
            .iter()
            .find(|o| o.uid == run)
            .context("owner")?
            .name
            .clone();
        let r = Api::<AgentRun>::default_namespaced(self.client.clone())
            .get(&owner_name)
            .await?;
        let status = r.status.context("no status")?;
        ensure!(
            active.active_run.as_deref() == Some(&run)
                && status.revision_ref.is_some()
                && active.active_revision == status.revision_ref,
            "wrong revision"
        );
        let id = |s: &str| uuid::Uuid::parse_str(s).map(|u| u.as_u128());
        ensure!(
            route_ok(
                id(uid)?,
                id(status.agent_uid.as_deref().context("uid")?)?,
                id(&run)?,
                id(r.metadata.uid.as_deref().context("run")?)?,
                status.phase == "Running" && r.spec.persistent,
                r.metadata.deletion_timestamp.is_none()
            ),
            "stale owner"
        );
        if definition.readiness == crate::services::Readiness::Reported {
            require_report(
                service,
                &status,
                &owner_name,
                r.metadata.resource_version.as_deref(),
            )?;
        }
        let s = svc.spec.as_ref().context("spec")?;
        let ports = s.ports.as_deref().unwrap_or_default();
        ensure!(
            s.type_.as_deref() == Some("ClusterIP") && ports.len() == 1,
            "unexpected service"
        );
        let port = u16::try_from(ports[0].port)?;
        let (host, ca) = match &definition.target {
            Target::Agent { port: expected } => {
                let host = svc
                    .annotations()
                    .get("workloads.grove/application-host")
                    .context("application-host")?;
                ensure!(
                    ports[0].name.as_deref() == Some(crate::services::APP_PORT_NAME)
                        && svc
                            .annotations()
                            .get("workloads.grove/application-service")
                            .is_some_and(|s| s == service)
                        && svc.annotations().get("workloads.grove/application-port")
                            == Some(&expected.to_string())
                        && host
                            .ends_with(&format!(".{}", a.domain().context("application domain")?)),
                    "wrong application"
                );
                (host.clone(), std::fs::read_to_string("/trust/ca.crt")?)
            }
            Target::Companion {
                host,
                ca,
                port: expected,
                ..
            } => {
                ensure!(
                    port == *expected
                        && ports[0].name.as_deref() == Some("wss")
                        && svc
                            .labels()
                            .get("workloads.grove/companion")
                            .is_some_and(|n| n == service),
                    "wrong companion"
                );
                (host.clone(), ca.clone())
            }
        };
        Ok(Plan {
            run,
            name: owner_name,
            ip: s.cluster_ip.as_deref().context("IP")?.parse()?,
            host,
            port,
            ca,
            preamble: definition.identity == crate::services::Identity::Preamble,
        })
    }
    async fn attach(&self, token: &str, c: &Value) -> Result<(Peer, Plan)> {
        let uid = field(c, "agent_uid")?;
        let service = field(c, "service")?;
        let names = [
            crate::services::application_name(uid, service),
            key("grove-", &format!("{uid}/{service}")),
        ];
        let mut changes = self.ready.subscribe();
        let mut backoff = Duration::from_millis(100);
        let mut budget = readiness::ConnectBudget::new();
        loop {
            let mut delay = Duration::from_secs(1);
            let route = self.plan(c).await;
            if let Some(waiting) = route
                .as_ref()
                .err()
                .and_then(|e| e.downcast_ref::<PendingService>())
            {
                if readiness::run_changed(self.client.clone(), &waiting.run, &waiting.version).await
                {
                    continue;
                }
            }
            if let Ok(plan) = route {
                let Some(tcp) = budget
                    .attempt(
                        TcpStream::connect((plan.ip, plan.port)),
                        &mut changes,
                        &names,
                    )
                    .await
                else {
                    continue;
                };
                let dial = async { handshake(&plan, tcp?, token).await };
                if let Ok(Ok(socket)) = timeout(Duration::from_secs(6), dial).await {
                    self.authorize(token).await?;
                    ensure!(self.plan(c).await? == plan, "route changed");
                    return Ok((socket, plan));
                }
                delay = backoff;
                backoff = (backoff * 2).min(Duration::from_secs(1));
            }
            readiness::wait(&mut changes, &names, delay).await;
        }
    }
}
// Admission can wait much longer than the client. Observe TLS EOF and
// transport errors without consuming any pipelined application data.
async fn while_connected<S: AsyncRead + Unpin, T>(
    client: &mut tokio::io::BufReader<S>,
    attach: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    use tokio::io::AsyncBufReadExt;
    tokio::pin!(attach);
    tokio::select! {
        biased;
        data = client.fill_buf() => {
            ensure!(!data?.is_empty(), "client disconnected during admission");
            attach.await
        }
        result = &mut attach => result,
    }
}

async fn connect(g: Gateway, mut client: tokio_rustls::server::TlsStream<TcpStream>) -> Result<()> {
    let (token, observe) =
        timeout(Duration::from_secs(8), crate::transport::read(&mut client)).await??;
    let c = timeout(Duration::from_secs(8), g.authorize(&token)).await??;
    let subject = field(&c, "sub")?;
    let revision = c["grant"]["accountRevision"]
        .as_i64()
        .context("account revision")?;
    let (admit, admitted) = tokio::sync::oneshot::channel();
    let mut guard = if observe {
        None
    } else {
        Some(
            Guard::acquire(
                Api::default_namespaced(g.client.clone()),
                field(&c, "agent_uid")?,
                crate::demand::idle()?,
                admitted,
            )
            .await?,
        )
    };
    let mut client = tokio::io::BufReader::new(client);
    tokio::select! {
        biased;
        _=fenced(&mut guard)=>(),
        _=g.disconnects.wait(subject, revision)=>(),
        r=async{
            let (mut peer,plan)=timeout(Duration::from_secs(if observe {4}else{90}),while_connected(&mut client, g.attach(&token,&c))).await??;
            let authority=format!("{}:{}",plan.host,plan.port);
            ensure!(authority.len()<=320,"invalid authority");
            client.write_u8(1).await?;
            client.write_u16(authority.len() as u16).await?;
            client.write_all(authority.as_bytes()).await?;
            client.flush().await?;
            let _ = admit.send(());
            tokio::io::copy_bidirectional(&mut client,&mut peer).await?;
            Ok::<_,anyhow::Error>(())
        }=>r?,
    }
    Ok(())
}
pub(crate) async fn serve() -> Result<()> {
    let g = Gateway::new(Client::try_default().await?);
    tokio::spawn(g.ready.clone().watch(g.client.clone()));
    tokio::spawn(g.disconnects.clone().watch(g.client.clone()));
    let acceptor = super::super::issuer::acceptor()?;
    let internal = listen(g.clone(), acceptor, "0.0.0.0:9443", None);
    if let Ok(host) = std::env::var("GROVE_NETWORK_OPERATOR") {
        let ca = std::fs::read_to_string("/operator/ca.crt")?;
        let directory = std::env::var_os("GROVE_DOWNLOAD_DIR").map(std::path::PathBuf::from);
        let routes = public::router(directory.as_deref())?;
        let public = listen(
            g,
            super::super::issuer::server_tls("/network")?,
            "0.0.0.0:9444",
            Some(Arc::new((host, ca, routes))),
        );
        tokio::try_join!(internal, public)?;
        Ok(())
    } else {
        internal.await
    }
}

async fn relay(
    g: Gateway,
    mut client: tokio_rustls::server::TlsStream<TcpStream>,
    host: &str,
    port: u16,
    ca: &str,
    routes: &axum::Router,
) -> Result<()> {
    use crate::transport::Channel;
    let limit = Duration::from_secs(8);
    let mut tag = [0; 4];
    timeout(limit, client.read_exact(&mut tag)).await??;
    if matches!(&tag, b"GET " | b"HEAD") {
        return public::serve(client, tag, routes.clone()).await;
    }
    let channel = Channel::read(&mut &tag[..]).await?;
    if channel == Channel::Service {
        return connect(g, client).await;
    }
    let mut upstream = timeout(limit, async {
        let tcp = TcpStream::connect((host, port)).await?;
        let mut io = server_connection(host, ca, tcp).await?;
        channel.write(&mut io).await?;
        Ok::<_, anyhow::Error>(io)
    })
    .await??;
    // Control protocols end when either peer disconnects. In particular,
    // do not let idle clients retain relay slots after operator timeouts.
    let (mut from_client, mut to_client) = tokio::io::split(&mut client);
    let (mut from_server, mut to_server) = tokio::io::split(&mut upstream);
    tokio::select! {
        r=tokio::io::copy(&mut from_client,&mut to_server)=>{r?;}
        r=tokio::io::copy(&mut from_server,&mut to_client)=>{r?;timeout(limit,to_client.shutdown()).await??;}
    }
    Ok(())
}

async fn listen(
    g: Gateway,
    acceptor: TlsAcceptor,
    addr: &str,
    operator: Option<Arc<(String, String, axum::Router)>>,
) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let limit = Arc::new(tokio::sync::Semaphore::new(1024));
    loop {
        let (tcp, _) = listener.accept().await?;
        let Ok(slot) = limit.clone().try_acquire_owned() else {
            continue;
        };
        let tls = acceptor.clone();
        let gateway = g.clone();
        let operator = operator.clone();
        tokio::spawn(async move {
            let _slot = slot;
            if let Ok(Ok(stream)) = timeout(Duration::from_secs(8), tls.accept(tcp)).await {
                if let Some(target) = operator {
                    let _ = relay(gateway, stream, &target.0, 9103, &target.1, &target.2).await;
                } else {
                    let _ = connect(gateway, stream).await;
                }
            }
        });
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn disconnect_cancels_blocked_admission() {
        let (caller, stream) = tokio::io::duplex(64);
        let mut client = tokio::io::BufReader::new(stream);
        let waiting = while_connected(&mut client, std::future::pending::<Result<()>>());
        tokio::pin!(waiting);
        assert!(futures_util::poll!(&mut waiting).is_pending());
        drop(caller);
        assert!(timeout(Duration::from_secs(1), waiting)
            .await
            .unwrap()
            .is_err());
    }

    #[tokio::test]
    async fn admission_preserves_early_application_bytes() -> Result<()> {
        let (mut caller, stream) = tokio::io::duplex(64);
        let mut client = tokio::io::BufReader::new(stream);
        caller.write_all(b"GET /").await?;
        while_connected(&mut client, async { Ok(()) }).await?;
        let mut bytes = [0; 5];
        client.read_exact(&mut bytes).await?;
        assert_eq!(&bytes, b"GET /");
        Ok(())
    }

    #[test]
    fn admission_requires_the_requested_service_on_each_check() -> Result<()> {
        let mut status = crate::resources::Status {
            last_reported_at: Some(chrono::Utc::now().to_rfc3339()),
            ..Default::default()
        };
        for ready in [
            None,
            Some(vec!["viewer".into()]),
            Some(vec!["app".into()]),
            Some(vec![]),
        ] {
            status.ready_services = ready;
            let result = require_report("app", &status, "owner", Some("35"));
            if status.ready_services.as_deref() == Some(&["app".to_owned()][..]) {
                result?;
            } else {
                let pending = result.unwrap_err().downcast::<PendingService>()?;
                assert_eq!(pending.run, "owner");
                assert_eq!(pending.version, "35");
            }
        }
        // A lagging Kubernetes watch can retain a ready list past lease expiry.
        status.ready_services = Some(vec!["app".into()]);
        for stale in [
            None,
            Some("1970-01-01T00:00:00Z".into()),
            Some("invalid".into()),
        ] {
            status.last_reported_at = stale;
            assert!(require_report("app", &status, "owner", Some("36")).is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn admission_requires_live_trust_and_current_account_watch() -> Result<()> {
        let (app, objects, _) = crate::tests::fixture().await;
        let directory = "configmaps/grove-account-revisions";
        let mut cm = json!({"metadata":{"name":"grove-account-revisions","resourceVersion":"1"},"data":{"revisions":"{}"}});
        {
            let mut k = objects.lock().await;
            k.get_mut("agents/shepherd").unwrap()["spec"]["services"] = json!(["viewer"]);
            k.insert("groverolebindings/read".into(),json!({"metadata":{"name":"read","resourceVersion":"8"},"spec":{"selector":{"matchLabels":{}},"subjects":[{"user":"alice"}],"role":"sample.test/read"}}));
            k.insert(directory.into(), cm.clone());
        }
        let a = app.agents.get("shepherd").await?;
        trust::sync(&app, &a).await?;
        let reply = {
            let store = app.db.lock().await;
            let db = store.connection();
            let (_, device) = crate::human::tests::enroll(db, "alice")?;
            tokens::issue(
                db,
                sessions::Caller::Device(&device),
                &a,
                "viewer",
                json!({"binding":"read","revision":"8","role":"sample.test/read"}),
            )?
        };
        let t = field(&reply, "token")?;
        let g = Gateway::new(app.client.clone());
        assert!(g.authorize(t).await.is_err());
        g.disconnects.apply(serde_json::from_value(cm.clone())?)?;
        let c = g.authorize(t).await?;
        let path = format!("agenttrusts/{}", a.id());
        let saved = objects.lock().await.remove(&path).unwrap();
        assert!(g.authorize(t).await.is_err());
        objects.lock().await.insert(path, saved);
        g.authorize(t).await?;
        cm["metadata"]["resourceVersion"] = json!("2");
        cm["data"]["revisions"] = json!(json!({(field(&c,"sub")?):99}).to_string());
        objects.lock().await.insert(directory.into(), cm.clone());
        assert!(g
            .authorize(t)
            .await
            .unwrap_err()
            .to_string()
            .contains("watch behind"));
        g.disconnects.apply(serde_json::from_value(cm)?)?;
        assert!(g
            .authorize(t)
            .await
            .unwrap_err()
            .to_string()
            .contains("revoked account"));
        Ok(())
    }
    #[tokio::test]
    async fn routing_requires_active_run_and_revision_even_if_service_is_still_present(
    ) -> Result<()> {
        let (app, k, _) = crate::tests::fixture().await;
        let mut a = app.agents.get("shepherd").await?;
        a.spec.services = vec!["example".into()];
        let a = app
            .agents
            .replace("shepherd", &Default::default(), &a)
            .await?;
        let mut spec = crate::resources::AgentRunSpec::new(crate::resources::Invocation::named(
            a.id(),
            "inbox".into(),
        ));
        spec.persistent = true;
        let r = app.submit("inbox", spec, &a).await?;
        let uid = r.uid().unwrap();
        let reference = r.status.as_ref().unwrap().revision_ref.as_ref().unwrap();
        let service = key("grove-", &format!("{}/example", a.id()));
        let claims = json!({"agent_uid":a.id(),"agent":"shepherd","service":"example","grant":{"role":"sample.test/read"}});
        {
            let mut objects = k.lock().await;
            let obj = objects.get_mut("agents/shepherd").unwrap();
            obj["spec"]["services"] = json!(["viewer"]);
            obj["status"] = json!({"phase":"Enabled","activeRun":uid,"activeRevision":reference});
            objects.get_mut("agentruns/inbox").unwrap()["status"]["phase"] = json!("Running");
            objects.insert(format!("services/{service}"),json!({
             "metadata":{"name":service,"labels":{"workloads.grove/run":uid,"workloads.grove/companion":"example"},
               "ownerReferences":[{"apiVersion":"agents.grove/v1alpha1","kind":"AgentRun","name":"inbox","uid":uid,"controller":true}]},
             "spec":{"type":"ClusterIP","clusterIP":"10.0.0.1","ports":[{"name":"wss","port":443}]}
           }));
        }
        let gateway = Gateway::new(app.client.clone());
        assert_eq!(gateway.plan(&claims).await?.run, uid);
        // A resident may still be running and serving during suspension.
        k.lock().await.get_mut("agents/shepherd").unwrap()["spec"]["suspended"] = json!(true);
        assert!(gateway.plan(&claims).await.is_err());
        k.lock().await.get_mut("agents/shepherd").unwrap()["spec"]["suspended"] = json!(false);
        assert_eq!(gateway.plan(&claims).await?.run, uid);
        k.lock().await.get_mut("agentruns/inbox").unwrap()["status"]["revisionRef"]["uid"] =
            json!("stale");
        assert!(gateway.plan(&claims).await.is_err());
        k.lock().await.get_mut("agentruns/inbox").unwrap()["status"]["revisionRef"] =
            json!(reference);
        k.lock().await.get_mut("agents/shepherd").unwrap()["status"]["activeRun"] =
            json!("successor");
        assert!(gateway.plan(&claims).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn authenticate_before_demand_even_when_no_run_exists() -> Result<()> {
        let (app, _, _) = crate::tests::fixture().await;
        let agent = app.agents.get("shepherd").await?;
        trust::sync(&app, &agent).await?;
        let api = Api::<AgentTrust>::default_namespaced(app.client.clone());
        let keys = api.get(&agent.id()).await?;
        let store = app.db.lock().await;
        let db = store.connection();
        let (_, device) = crate::human::tests::enroll(db, "alice")?;
        let reply = tokens::issue(
            db,
            sessions::Caller::Device(&device),
            &agent,
            "viewer",
            json!({"role":"sample.test/read"}),
        )?;
        let t = field(&reply, "token")?;
        assert_eq!(trust_name(t)?, agent.id());
        let claims = verify(t, &keys)?;
        assert_eq!(claims["service"], "viewer");
        let mut foreign = keys.clone();
        foreign.metadata.owner_references.as_mut().unwrap()[0].uid = "other".into();
        assert!(verify(t, &foreign).is_err());
        let (header, tail) = t.split_once('.').unwrap();
        let (_, signature) = tail.split_once('.').unwrap();
        let mut changed = claims.clone();
        changed["service"] = json!("app");
        let forged = format!("{header}.{}.{signature}", B64.encode(changed.to_string()));
        assert!(verify(&forged, &keys).is_err());
        tokens::manage(db, &agent.id(), "rotate-key", "")?;
        assert!(tokens::issue(
            db,
            sessions::Caller::Device(&device),
            &agent,
            "viewer",
            json!({})
        )
        .is_err());
        drop(store);
        trust::sync(&app, &agent).await?;
        verify(t, &api.get(&agent.id()).await?)?;
        tokens::manage(
            app.db.lock().await.connection(),
            &agent.id(),
            "revoke-token",
            field(&reply, "jti")?,
        )?;
        trust::sync(&app, &agent).await?;
        assert!(verify(t, &api.get(&agent.id()).await?).is_err());
        Ok(())
    }
}

#[cfg(test)]
#[path = "network_test.rs"]
mod network_test;

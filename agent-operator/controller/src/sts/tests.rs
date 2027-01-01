use super::*;
use crate::{
    api,
    resources::{AgentRunSpec, Definition, Invocation},
    tests::{fixture, prepare},
};
use axum::{
    body::{to_bytes, Body},
    http::Request,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use ring::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_FIXED};
use tower::ServiceExt;

const ORIGIN: &str = "https://identity.example.org";
const AUD: &str = "https://inventory.example.org";
fn policy(agent: &str) -> String {
    json!([{"agentUid":agent,"member":"tools","audience":AUD,"scopes":["inventory.read","inventory.list"]}]).to_string()
}
fn exchange() -> Exchange {
    Exchange {
        scope: "inventory.read".into(),
        audience: AUD.into(),
        subject_token: None,
    }
}

async fn call(app: &App, token: &str, path: &str, payload: Value) -> Result<Value> {
    let res = api::router(app.clone())
        .oneshot(
            Request::post(path)
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))?,
        )
        .await?;
    if res.status() == StatusCode::FORBIDDEN {
        return Ok(Value::Null);
    }
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");
    Ok(serde_json::from_slice(
        &to_bytes(res.into_body(), 65536).await?,
    )?)
}
async fn get_json(app: &App, path: &str) -> Result<Value> {
    let res = routes(app.clone())
        .oneshot(Request::get(path).body(Body::empty())?)
        .await?;
    assert_eq!(res.status(), 200);
    Ok(serde_json::from_slice(
        &to_bytes(res.into_body(), 65536).await?,
    )?)
}
// Verify using only the published discovery material, independently of the signer.
fn verify(token: &str, jwks: &Value, typ: &str) -> Result<Value> {
    let (input, signature) = token.rsplit_once('.').unwrap();
    let (h, p) = input.split_once('.').unwrap();
    let header: Value = serde_json::from_slice(&B64.decode(h)?)?;
    let key = jwks["keys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["kid"] == header["kid"])
        .context("no matching key")?;
    ensure!(
        key.get("d").is_none()
            && key["alg"] == "ES256"
            && header["typ"] == typ
            && header["alg"] == "ES256",
        "unexpected JWT"
    );
    let mut bytes = vec![4];
    for part in ["x", "y"] {
        bytes.extend(B64.decode(key[part].as_str().unwrap())?);
    }
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, bytes)
        .verify(input.as_bytes(), &B64.decode(signature)?)
        .map_err(|_| anyhow::anyhow!("signature"))?;
    Ok(serde_json::from_slice(&B64.decode(p)?)?)
}

#[tokio::test]
async fn launch_discovery_and_live_member_policy() -> Result<()> {
    let (mut app, objects, _) = fixture().await;
    let a = app
        .create_agent(
            "reviewer",
            Definition {
                instructions: "Observe".into(),
                ..Default::default()
            },
            &app.root,
            &app.root,
        )
        .await?;
    let id = a.id();
    let r = app
        .submit(
            "job",
            AgentRunSpec::new(Invocation::named(id.clone(), "work".into())),
            &a,
        )
        .await?;
    let run = r.uid().unwrap();
    let proof_id = r.status.clone().unwrap().revision_ref.unwrap().uid;
    let rt = format!("rt1.{}", "b".repeat(64));
    let tools;
    {
        let mut store = app.db.lock().await;
        tools = prepare(&mut store, &a, &run);
        let db = store.connection();
        app.sts = Some(Arc::new(Issuer::new(db, ORIGIN.into(), &policy(&id))?));
        db.execute(
            "INSERT INTO workloads(run,sandbox,process) VALUES(?,?,?)",
            params![run, Uuid::new_v4().to_string(), Uuid::new_v4().to_string()],
        )?;
        db.execute(
            "INSERT INTO runtime_sessions(run,digest,launch) VALUES(?,?,?)",
            params![
                run,
                hash(&rt),
                json!({"agent":id,"run":run,"persistent":true}).to_string()
            ],
        )?;
        db.execute(
            "INSERT INTO bootstrap VALUES(?,'current',unixepoch()+300,'pod')",
            [&run],
        )?;
    }
    app.reconcile_agent(&a, &[], &[], std::slice::from_ref(&r))
        .await?;
    let renew = json!({"op":"identity","run":run});
    assert!(call(&app, &rt, "/v1/runtime", renew.clone())
        .await?
        .is_null());
    let launch = call(&app, &rt, "/v1/runtime", json!({"op":"launch","run":run})).await?;
    let proof = launch["identity"]["subject_token"]
        .as_str()
        .context("automatic identity")?;
    let url = format!("/identities/{id}");
    let meta = get_json(&app, &format!("{url}/.well-known/openid-configuration")).await?;
    assert_eq!(meta["issuer"], format!("{ORIGIN}{url}"));
    let jwks = get_json(
        &app,
        meta["jwks_uri"]
            .as_str()
            .unwrap()
            .strip_prefix(ORIGIN)
            .unwrap(),
    )
    .await?;
    let claims = verify(proof, &jwks, IDENTITY_TYPE)?;
    assert_eq!(claims["member"], "agent");
    assert_eq!(claims["revision_uid"], proof_id);
    assert_eq!(claims["aud"], format!("{ORIGIN}/federation"));
    assert_ne!(
        call(&app, &rt, "/v1/runtime", renew.clone()).await?["subject_token"],
        proof
    );
    let req = json!({"action":"exchange","run":run,"audience":AUD,"scope":"inventory.read"});
    let agent_req = json!({"op":"exchange","run":run,"audience":AUD,"scope":"inventory.read"});
    assert!(call(&app, &rt, "/v1/runtime", agent_req).await?.is_null());
    assert!(call(&app, &rt, "/v1/call", req.clone()).await?.is_null());
    assert!(call(&app, &tools, "/v1/runtime", renew).await?.is_null());
    for (field, v) in [
        ("member", "tools"),
        ("sub", "someone"),
        ("run", "another"),
        ("scope", "inventory.write"),
        ("audience", "elsewhere"),
        ("subject_token", proof),
    ] {
        let mut bad = req.clone();
        bad[field] = json!(v);
        assert!(
            call(&app, &tools, "/v1/call", bad).await?.is_null(),
            "{field}"
        );
    }
    let tools_proof = call(
        &app,
        &tools,
        "/v1/call",
        json!({"action":"identity","run":run}),
    )
    .await?;
    let mut explicit = req.clone();
    explicit["subject_token"] = tools_proof["subject_token"].clone();
    let reply = call(&app, &tools, "/v1/call", explicit.clone()).await?;
    let token = reply["access_token"].as_str().context("external token")?;
    let global = get_json(&app, "/federation/jwks").await?;
    let discovery = get_json(&app, "/federation/.well-known/openid-configuration").await?;
    let external = verify(token, &global, "grove-federation+jwt")?;
    assert_eq!(external["iss"], discovery["issuer"]);
    assert_eq!(external["aud"], AUD);
    assert_eq!(external["sub"], format!("agent:{id}"));
    assert_eq!(external["run_uid"], run);
    assert_eq!(external["member"], "tools");
    assert_eq!(external["revision_uid"], proof_id);
    assert_eq!(external["scope"], "inventory.read");
    assert_eq!(
        external["exp"].as_i64().unwrap() - external["iat"].as_i64().unwrap(),
        300
    );
    assert!(verify(token, &jwks, "grove-federation+jwt").is_err());
    assert!(verify(proof, &global, IDENTITY_TYPE).is_err());
    assert!(call(&app, &tools, "/v1/call", req.clone()).await?["access_token"].is_string());

    objects.lock().await.get_mut("agents/reviewer").unwrap()["spec"]["suspended"] = json!(true);
    assert!(call(&app, &tools, "/v1/call", explicit.clone())
        .await?
        .is_null());
    objects.lock().await.get_mut("agents/reviewer").unwrap()["spec"]["suspended"] = json!(false);
    {
        let store = app.db.lock().await;
        let db = store.connection();
        let saved: String = db.query_row(
            "SELECT launch FROM runtime_sessions WHERE run=?",
            [&run],
            |r| r.get(0),
        )?;
        assert!(!saved.contains(proof));
        let count:i64=db.query_row("SELECT count(*) FROM sts_events WHERE result='issued' AND revision=? AND member='tools'",[proof_id],|r|r.get(0))?;
        assert_eq!(count, 2);
        db.execute("UPDATE workloads SET lost=1 WHERE run=?", [&run])?;
    }
    assert!(call(&app, &tools, "/v1/call", explicit.clone())
        .await?
        .is_null());
    app.db
        .lock()
        .await
        .connection()
        .execute("DELETE FROM runtime_sessions WHERE run=?", [run])?;
    assert!(call(&app, &tools, "/v1/call", explicit).await?.is_null());
    Ok(())
}

#[test]
fn per_agent_keys_rotation_expiry_and_default_deny() -> Result<()> {
    let db = Connection::open_in_memory()?;
    let agent_uid = Uuid::new_v4().to_string();
    let policy = policy(&agent_uid);
    let issuer = Issuer::new(&db, ORIGIN.into(), &policy)?;
    let source = Source {
        agent_uid,
        run_uid: "r1".into(),
        revision_uid: "v1".into(),
        member: Member::Tools,
    };
    let owner = &source.agent_uid;
    let now = crate::reconcile::now();
    let proof = issuer.identity(&db, &source, now)?;
    let request = || Exchange {
        subject_token: Some(proof.clone()),
        ..exchange()
    };
    assert!(Issuer::new(&db, ORIGIN.into(), "[]")?
        .exchange(&db, &source, request(), now)
        .is_err());
    assert!(issuer
        .exchange(&db, &source, request(), now + IDENTITY_TTL)
        .is_err());
    let mut other = source.clone();
    other.run_uid = "r2".into();
    assert!(issuer.exchange(&db, &other, request(), now).is_err());
    other.agent_uid = Uuid::new_v4().to_string();
    let foreign = issuer.identity(&db, &other, now)?;
    assert!(issuer
        .exchange(
            &db,
            &source,
            Exchange {
                subject_token: Some(foreign),
                ..exchange()
            },
            now
        )
        .is_err());
    let original = keys::public(&db, owner)?["keys"][0]["kid"]
        .as_str()
        .unwrap()
        .to_owned();
    keys::rotate(&db, owner, None, "admin")?;
    assert_eq!(
        keys::public(&db, owner)?["keys"].as_array().unwrap().len(),
        2
    );
    let reply = issuer.exchange(&db, &source, request(), now)?;
    let token = reply["access_token"].as_str().unwrap();
    assert!(issuer
        .exchange(
            &db,
            &source,
            Exchange {
                subject_token: Some(token.into()),
                ..exchange()
            },
            now
        )
        .is_err());
    assert!(keys::rotate(&db, GLOBAL, Some(&original), "admin").is_err());
    keys::rotate(&db, owner, Some(&original), "admin")?;
    assert!(issuer.exchange(&db, &source, request(), now).is_err());
    let old = keys::public(&db, GLOBAL)?["keys"][0]["kid"]
        .as_str()
        .unwrap()
        .to_owned();
    keys::rotate(&db, GLOBAL, None, "admin")?;
    verify(token, &keys::public(&db, GLOBAL)?, "grove-federation+jwt")?;
    keys::rotate(&db, GLOBAL, Some(&old), "admin")?;
    assert!(verify(token, &keys::public(&db, GLOBAL)?, "grove-federation+jwt").is_err());
    let restarted = Issuer::new(&db, ORIGIN.into(), &policy)?;
    assert!(restarted.exchange(&db, &source, exchange(), now).is_ok());
    Ok(())
}

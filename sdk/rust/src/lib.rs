//! Grove's agent-side HTTP client. No incoming socket or Kubernetes credentials.
use anyhow::{bail, ensure, Context, Result};
use reqwest::{header::HeaderValue, Client, StatusCode, Url};
use serde_json::{json, Value};
use std::{env, time::Duration};

/// Refresh a resident snapshot at this interval even when nothing changes.
pub const HEARTBEAT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    Busy,
    Idle,
    Unknown,
}

pub struct GroveRuntime {
    client: Client,
    endpoint: Url,
    authorization: HeaderValue,
    run: String,
}

/// Obtained only after the operator binds the launch to this process.
pub struct Session {
    runtime: GroveRuntime,
    launch: Value,
}

impl GroveRuntime {
    pub fn from_env() -> Result<Self> {
        Self::new(
            &env::var("GROVE_RUNTIME_URL")?,
            &env::var("GROVE_RUNTIME_TOKEN")?,
            env::var("RUN_ID")?,
        )
    }

    fn new(url: &str, token: &str, run: String) -> Result<Self> {
        let endpoint = Url::parse(url)?;
        ensure!(
            endpoint.scheme() == "http"
                && endpoint.has_host()
                && endpoint.path() == "/v1/runtime"
                && endpoint.username().is_empty()
                && endpoint.password().is_none()
                && endpoint.query().is_none()
                && endpoint.fragment().is_none(),
            "invalid Grove endpoint"
        );
        ensure!(
            !token.is_empty() && !run.is_empty(),
            "missing runtime identity"
        );
        let mut authorization = HeaderValue::from_str(&format!("Bearer {token}"))?;
        authorization.set_sensitive(true);
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(45))
            .build()?;
        Ok(Self {
            client,
            endpoint,
            authorization,
            run,
        })
    }

    async fn post(&self, body: &Value) -> Result<Value> {
        let launch = body["op"] == "launch";
        let mut delay = Duration::from_millis(250);
        loop {
            let response = self
                .client
                .post(self.endpoint.clone())
                .header(reqwest::header::AUTHORIZATION, self.authorization.clone())
                .json(body)
                .send()
                .await;
            match response {
                Ok(r) if r.status() == StatusCode::OK => match r.json::<Value>().await {
                    Ok(v) if launch && v["starting"] == true => (),
                    Ok(v) => return Ok(v),
                    Err(e) if !launch && (e.is_body() || e.is_timeout()) => (),
                    Err(e) => return Err(e.into()),
                },
                Ok(r) if !launch && r.status().is_server_error() => (),
                Ok(r) => bail!("Grove rejected runtime request ({})", r.status()),
                Err(e) if !launch && (e.is_connect() || e.is_timeout() || e.is_request()) => (),
                Err(e) => return Err(e.into()),
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_secs(5));
        }
    }

    /// A lost launch response is ambiguous. Only an explicit starting reply is retried.
    pub async fn launch(self) -> Result<Session> {
        let launch = self.post(&json!({"op":"launch","run":self.run})).await?;
        ensure!(launch["run"] == self.run, "wrong run");
        for key in ["agent", "sandbox", "process"] {
            ensure!(
                launch[key].as_str().is_some_and(|s| !s.is_empty()),
                "missing {key}"
            );
        }
        launch["persistent"]
            .as_bool()
            .context("missing launch mode")?;
        Ok(Session {
            runtime: self,
            launch,
        })
    }
}

impl Session {
    pub fn config(&self) -> &Value {
        &self.launch
    }

    pub fn requires_report(&self, service: &str) -> bool {
        self.launch["persistent"] == true
            && self.launch["reportedServices"]
                .as_array()
                .is_some_and(|names| names.iter().any(|n| n == service))
    }

    async fn send(&self, op: &str, mut body: Value) -> Result<()> {
        body["op"] = json!(op);
        for k in ["run", "agent", "sandbox", "process"] {
            body[k] = self.launch[k].clone();
        }
        self.runtime.post(&body).await?;
        Ok(())
    }

    /// Replace the resident snapshot. Send on startup, transitions and each HEARTBEAT.
    pub async fn status(&mut self, ready_services: &[&str], activity: Activity) -> Result<()> {
        ensure!(
            self.launch["persistent"] == true,
            "status requires a resident"
        );
        for (i, service) in ready_services.iter().enumerate() {
            ensure!(
                self.requires_report(service) && !ready_services[..i].contains(service),
                "invalid reported service"
            );
        }
        let state = match activity {
            Activity::Busy => "Busy",
            Activity::Idle => "Idle",
            Activity::Unknown => "Unknown",
        };
        self.send(
            "status",
            json!({"readyServices":ready_services,"activity":state}),
        )
        .await
    }

    /// Finish a one-shot task. Receipt fields cannot override the launch identity.
    pub async fn complete(self, receipt: Value) -> Result<()> {
        ensure!(
            self.launch["persistent"] == false && receipt.is_object(),
            "expected one-shot receipt"
        );
        self.send("result", receipt).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::HeaderMap, routing::post, Json, Router};
    use std::sync::{Arc, Mutex};

    async fn fixture(replies: Vec<(StatusCode, Value)>) -> (GroveRuntime, Arc<Mutex<Vec<Value>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let replies = Arc::new(Mutex::new(replies.into_iter()));
        let app = Router::new().route(
            "/v1/runtime",
            post(move |headers: HeaderMap, Json(body): Json<Value>| {
                let log = log.clone();
                let replies = replies.clone();
                async move {
                    assert_eq!(headers["authorization"], "Bearer fake");
                    log.lock().unwrap().push(body);
                    let (status, response) =
                        replies.lock().unwrap().next().expect("unexpected call");
                    (status, Json(response))
                }
            }),
        );
        let sock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1/runtime", sock.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(sock, app).await.unwrap() });
        (GroveRuntime::new(&url, "fake", "r".into()).unwrap(), seen)
    }

    fn launch(persistent: bool) -> Value {
        json!({"run":"r","sandbox":"s","process":"p","agent":"a","persistent":persistent,
               "reportedServices":["app"]})
    }

    #[tokio::test]
    async fn readiness_is_scoped_and_retry_safe() -> Result<()> {
        let ok = StatusCode::OK;
        let (client, seen) = fixture(vec![
            (ok, json!({"starting":true})),
            (ok, launch(true)),
            (StatusCode::SERVICE_UNAVAILABLE, json!({})),
            (ok, json!({})),
            (ok, json!({})),
        ])
        .await;
        let mut session = client.launch().await?;
        assert!(session
            .status(&["unassigned"], Activity::Idle)
            .await
            .is_err());
        session.status(&["app"], Activity::Busy).await?;
        session.status(&[], Activity::Unknown).await?;
        let log = seen.lock().unwrap();
        assert_eq!(log.len(), 5);
        assert_eq!(log[0], json!({"op":"launch","run":"r"}));
        assert_eq!(log[0], log[1]);
        assert_eq!(log[2], log[3]);
        for (i, ready, activity) in [(3, vec!["app"], "Busy"), (4, vec![], "Unknown")] {
            assert_eq!(
                log[i],
                json!({"op":"status","readyServices":ready,"activity":activity,"run":"r","sandbox":"s","process":"p","agent":"a"})
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn ambiguous_launch_is_never_replayed() {
        let (client, seen) = fixture(vec![
            (StatusCode::BAD_GATEWAY, json!({})),
            (StatusCode::OK, launch(true)),
        ])
        .await;
        assert!(client.launch().await.is_err());
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn receipt_cannot_override_identity() -> Result<()> {
        let (client, seen) = fixture(vec![
            (StatusCode::OK, launch(false)),
            (StatusCode::OK, json!({})),
        ])
        .await;
        let mut session = client.launch().await?;
        assert!(session.status(&["app"], Activity::Busy).await.is_err());
        session
            .complete(json!({"op":"status","run":"other","answer":"done"}))
            .await?;
        assert_eq!(
            seen.lock().unwrap()[1],
            json!({"op":"result","run":"r","agent":"a","process":"p","sandbox":"s","answer":"done"})
        );
        Ok(())
    }
}

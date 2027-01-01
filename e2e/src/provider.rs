//! Loopback Responses fixture. An isolated deployment routes synthetic keys here via TLS ingress.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    io::Read,
    sync::{Arc, Mutex},
    thread,
};
use tiny_http::{Header, Response, Server};
use uuid::Uuid;

#[derive(Default)]
pub struct Probe(Mutex<Option<Expected>>);
struct Expected {
    tag: String,
    key: String,
    model: String,
    command: bool,
    stage: usize,
    failed: bool,
    titled: bool,
}
impl Probe {
    pub fn serve(port: u16) -> Result<Arc<Self>> {
        ensure!(port != 0, "specify a loopback port");
        let server = Server::http(("127.0.0.1", port)).map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(Self::start(server))
    }
    fn start(server: Server) -> Arc<Self> {
        let shared = Arc::new(Self::default());
        let probe = shared.clone();
        thread::spawn(move || {
            while Arc::strong_count(&probe) > 1 {
                let Ok(Some(mut req)) = server.recv_timeout(std::time::Duration::from_millis(200))
                else {
                    continue;
                };
                let result = (|| -> Result<_> {
                    ensure!(
                        req.method() == &tiny_http::Method::Post
                            && req.url().ends_with("/responses"),
                        "unexpected route"
                    );
                    let body: Value = serde_json::from_reader(req.as_reader().take(8 << 20))?;
                    let mut auth = req
                        .headers()
                        .iter()
                        .filter(|h| h.field.equiv("Authorization"));
                    let bearer = auth.next().context("missing authorization")?.value.as_str();
                    ensure!(auth.next().is_none(), "multiple authorizations");
                    let mut lock = probe.0.lock().unwrap();
                    let expected = lock.as_mut().context("no active turn")?;
                    expected.respond(&body, bearer)
                })();
                match result {
                    Ok(data) => {
                        let _ = req.respond(Response::from_string(data).with_header(
                            Header::from_bytes("Content-Type", "text/event-stream").unwrap(),
                        ));
                    }
                    Err(err) => {
                        if let Some(active) = probe.0.lock().unwrap().as_mut() {
                            active.failed = true
                        }
                        eprintln!("provider rejected request ({err})");
                        let _ = req.respond(Response::empty(403));
                    }
                }
            }
        });
        shared
    }
    pub fn arm(&self, tag: &str, key: String, model: &str, command: bool) {
        *self.0.lock().unwrap() = Some(Expected {
            tag: tag.into(),
            key,
            model: model.into(),
            command,
            stage: 0,
            failed: false,
            titled: false,
        });
    }
    pub fn verify(&self) -> Result<()> {
        let e = self.0.lock().unwrap().take().context("no expected turn")?;
        ensure!(
            !e.failed && e.stage == 1 + usize::from(e.command),
            "provider did not verify every request"
        );
        Ok(())
    }
}
impl Expected {
    fn respond(&mut self, body: &Value, bearer: &str) -> Result<String> {
        ensure!(
            bearer == format!("Bearer {}", self.key) && body["model"] == self.model,
            "incorrect inference route"
        );
        let input = body["input"].as_array().context("no inputs")?;
        let last = input
            .iter()
            .rposition(|v| v["role"] == "user")
            .context("missing user")?;
        ensure!(
            input[last]["content"].to_string().contains(&self.tag),
            "wrong turn"
        );
        let id = Uuid::new_v4().simple().to_string();
        let call = format!("call_{}", self.tag);
        // Codex may request a structured title after the first user turn.
        // It must use that turn's credentials and never satisfies a chat assertion.
        let title = body["text"]["format"]["schema"]["properties"]["title"].is_object()
            && body["tools"].as_array().is_some_and(Vec::is_empty);
        let output = if title {
            ensure!(
                !self.titled && self.stage == 1 && !self.command,
                "unexpected title request"
            );
            self.titled = true;
            json!({"type":"message","id":format!("msg_{id}"),"role":"assistant","status":"completed","content":[{"type":"output_text","text":json!({"title":"Terminal test"}).to_string(),"annotations":[]}]})
        } else {
            match (self.command, self.stage) {
                (true, 0) => {
                    let tools = body["tools"].as_array().context("no tools")?;
                    let command = format!("printf '%s%s' sandbox- {}", self.tag);
                    let has = |n: &str| tools.iter().any(|v| v["name"] == n);
                    let (name, args) = if has("exec_command") {
                        ("exec_command", json!({"cmd":command}))
                    } else if has("shell_command") {
                        ("shell_command", json!({"command":command}))
                    } else if has("shell") {
                        ("shell", json!({"command":["sh","-c",command]}))
                    } else {
                        bail!("no supported shell tool")
                    };
                    json!({"type":"function_call","id":format!("fc_{id}"),"call_id":call,"name":name,"arguments":args.to_string(),"status":"completed"})
                }
                (false, 0) | (true, 1) => {
                    if self.command {
                        ensure!(
                            input[last + 1..]
                                .iter()
                                .any(|v| v["type"] == "function_call_output"
                                    && v["call_id"] == call
                                    && v["output"]
                                        .to_string()
                                        .contains(&format!("sandbox-{}", self.tag))),
                            "missing command result"
                        )
                    }
                    json!({"type":"message","id":format!("msg_{id}"),"role":"assistant","status":"completed","content":[{"type":"output_text","text":format!("ack-{}",self.tag),"annotations":[]}]})
                }
                _ => bail!("unexpected extra inference"),
            }
        };
        if !title {
            self.stage += 1;
        }
        let mut item = output.clone();
        item["status"] = json!("in_progress");
        if item["type"] == "message" {
            item["content"] = json!([])
        }
        let mut response = json!({"id":format!("resp_{id}"),"object":"response","model":self.model,"status":"in_progress","output":[]});
        let mut events = vec![
            json!({"type":"response.created","response":response}),
            json!({"type":"response.output_item.added","output_index":0,"item":item}),
        ];
        if output["type"] == "message" {
            events.push(json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"item_id":output["id"],"delta":output["content"][0]["text"]}));
        }
        events.push(json!({"type":"response.output_item.done","output_index":0,"item":output}));
        response["output"] = json!([output]);
        response["status"] = json!("completed");
        events.push(json!({"type":"response.completed","response":response}));
        Ok(events
            .into_iter()
            .enumerate()
            .map(|(i, mut v)| {
                v["sequence_number"] = json!(i);
                format!("event: {}\ndata: {v}\n\n", v["type"].as_str().unwrap())
            })
            .collect())
    }
}
#[test]
fn checks_key_and_model_again_on_command_continuation() -> Result<()> {
    let mut expected = Expected {
        tag: "fresh".into(),
        key: "alice".into(),
        model: "a".into(),
        command: true,
        stage: 0,
        failed: false,
        titled: false,
    };
    let mut body = json!({"model":"a","tools":[{"name":"exec_command"}],"input":[{"role":"user","content":"fresh"}]});
    assert!(expected.respond(&body, "Bearer bob").is_err());
    assert!(
        expected
            .respond(&body, "Bearer alice")?
            .contains("exec_command")
    );
    assert!(expected.respond(&body, "Bearer alice").is_err());
    body["input"].as_array_mut().unwrap().push(
        json!({"type":"function_call_output","call_id":"call_fresh","output":"sandbox-fresh"}),
    );
    assert!(expected.respond(&body, "Bearer bob").is_err());
    body["model"] = json!("b");
    assert!(expected.respond(&body, "Bearer alice").is_err());
    body["model"] = json!("a");
    assert!(
        expected
            .respond(&body, "Bearer alice")?
            .contains("ack-fresh")
    );
    Ok(())
}

#[test]
fn receives_real_http_authorization_and_returns_sse() -> Result<()> {
    use std::{io::Write, net::TcpStream};
    let server = Server::http(("127.0.0.1", 0)).map_err(|e| anyhow::anyhow!("{e}"))?;
    let addr = server.server_addr().to_ip().unwrap();
    let probe = Probe::start(server);
    let body = json!({"model":"a","input":[{"role":"user","content":"fresh"}]}).to_string();
    for (key, ok) in [("bob", false), ("alice", true)] {
        probe.arm("fresh", "alice".into(), "a", false);
        let mut client = TcpStream::connect(addr)?;
        client.set_read_timeout(Some(std::time::Duration::from_secs(2)))?;
        write!(
            client,
            "POST /v1/responses HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {key}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )?;
        let mut response = String::new();
        client.read_to_string(&mut response)?;
        assert_eq!(response.contains("response.completed"), ok);
        assert_eq!(response.contains("ack-fresh"), ok);
        assert_eq!(probe.verify().is_ok(), ok);
    }
    Ok(())
}

#[test]
fn title_is_independently_checked_and_cannot_replace_a_reply() -> Result<()> {
    let mut expected = Expected {
        tag: "test".into(),
        key: "alice".into(),
        model: "a".into(),
        command: false,
        stage: 0,
        titled: false,
        failed: false,
    };
    let mut body = json!({"model":"a","input":[{"role":"user","content":"test"}],"tools":[],"text":{"format":{"schema":{"properties":{"title":{"type":"string"}}}}}});
    assert!(expected.respond(&body, "Bearer alice").is_err());
    let format = body["text"].take();
    expected.respond(&body, "Bearer alice")?;
    body["text"] = format;
    assert!(expected.respond(&body, "Bearer bob").is_err());
    assert!(
        expected
            .respond(&body, "Bearer alice")?
            .contains("Terminal test")
    );
    assert!(expected.respond(&body, "Bearer alice").is_err());
    assert_eq!(expected.stage, 1);
    Ok(())
}

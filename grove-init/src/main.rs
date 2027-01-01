//! Use the same policy-enforced OpenShell provider channel as the workload.
//! Do not follow redirects, honor ambient proxies or print response data.
use grove_init::{admit, Assignment, Member, Process};
use reqwest::{blocking::Client, redirect::Policy, StatusCode, Url};
use serde::Deserialize;
use std::{
    env,
    io::Read,
    os::unix::process::CommandExt,
    path::PathBuf,
    process::Command,
    time::{Duration, Instant},
};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Handoff {
    agent: String,
    run: String,
    member: String,
    attempt: String,
    settings: Settings,
    public_key: String,
    workload_token: String,
}

fn id(s: &str) -> Option<u128> {
    let u = Uuid::parse_str(s).ok()?;
    (u.to_string() == s && !u.is_nil()).then_some(u.as_u128())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    uid: u32,
    gid: u32,
    task: String,
    inference_key: Option<String>,
    authority: String,
    ports: std::collections::BTreeMap<String, u16>,
    direct: bool,
    servers: Option<serde_json::Value>,
}

impl Settings {
    fn apply(self, child: &mut Command) -> Option<()> {
        child
            .env("HOME", "/sandbox/data")
            .env("TASK_ID", self.task)
            .env("MCP_AUTHORITY", self.authority);
        if let Some(key) = self.inference_key {
            if key.is_empty()
                || key.starts_with("GROVE_")
                || key.starts_with("LD_")
                || matches!(
                    key.as_str(),
                    "AGENT_OPERATOR_TOKEN"
                        | "PATH"
                        | "HOME"
                        | "TASK_ID"
                        | "RUN_ID"
                        | "MCP_AUTHORITY"
                        | "MCP_SCHEME"
                )
                || !key
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            {
                return None;
            }
            child.env(&key, env::var_os(&key)?);
        }
        if self.direct {
            child.env("MCP_SCHEME", "https");
        }
        if let Some(servers) = self.servers {
            if !self.direct {
                return None;
            }
            child.env("GROVE_MCP_SERVERS", serde_json::to_string(&servers).ok()?);
        }
        if let Some(port) = self.ports.get("app") {
            child.env("GROVE_SERVICE_PORT", port.to_string());
        }
        if !self.ports.is_empty() {
            child.env(
                "GROVE_SERVICE_PORTS",
                serde_json::to_string(&self.ports).ok()?,
            );
        }
        Some(())
    }
}

fn poll<T: serde::de::DeserializeOwned>(
    client: &Client,
    url: &Url,
    token: &str,
    body: &serde_json::Value,
    limit: Duration,
) -> Option<T> {
    let deadline = Instant::now() + limit;
    loop {
        let timeout = deadline.checked_duration_since(Instant::now())?;
        let mut resp = client
            .post(url.clone())
            .timeout(timeout.min(Duration::from_secs(30)))
            .bearer_auth(token)
            .json(body)
            .send()
            .ok()?;
        if resp.status() == StatusCode::ACCEPTED {
            std::thread::sleep(Duration::from_millis(150));
            continue;
        }
        if resp.status() != StatusCode::OK {
            return None;
        }
        let mut buf = Vec::new();
        (&mut resp).take(16385).read_to_end(&mut buf).ok()?;
        if buf.len() > 16384 {
            return None;
        }
        return serde_json::from_slice(&buf).ok();
    }
}

fn seal_descriptors() -> std::io::Result<()> {
    // SAFETY: this only marks open descriptors above stderr close-on-exec.
    if unsafe {
        libc::syscall(
            libc::SYS_close_range,
            3u32,
            u32::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        )
    } == 0
    {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() != Some(libc::ENOSYS) {
        return Err(error);
    }
    // Some user-mode ARM emulators lack close_range. The HTTP client is
    // already dropped. Require CLOEXEC on every remaining non-stdio FD.
    for entry in std::fs::read_dir("/proc/self/fd")? {
        let fd = entry?
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<i32>().ok())
            .ok_or(std::io::ErrorKind::InvalidData)?;
        // SAFETY: F_SETFD takes an integer flag and does not consume the FD.
        if fd > 2 && unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

fn seal_process() -> Process {
    // SAFETY: these calls have only scalar parameters. Set CLOEXEC rather
    // than closing live Rust-owned descriptors. Only stdio survives exec.
    unsafe {
        Process {
            uid: libc::geteuid(),
            gid: libc::getegid(),
            no_new_privs: libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0
                && libc::prctl(libc::PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) == 1,
            descriptors_sealed: seal_descriptors().is_ok(),
        }
    }
}

fn prepare() -> Option<Command> {
    let mut args = env::args_os().skip(1);
    if args.next()? != "agent" {
        return None;
    }
    let agent = args.next()?.into_string().ok()?;
    let run = args.next()?.into_string().ok()?;
    let attempt = args.next()?.into_string().ok()?;
    let attempt_id = id(&attempt)?;
    if args.next()? != "--" {
        return None;
    }
    let path = PathBuf::from(args.next()?);
    if !path.is_absolute() {
        return None;
    }
    let endpoint = "GROVE_RUNTIME_URL";
    let credential = "GROVE_RUNTIME_TOKEN";
    let route = "/v1/runtime";
    let address = env::var(endpoint).ok()?;
    let url = Url::parse(&address).ok()?;
    if url.scheme() != "http"
        || url.path() != route
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let token = env::var(credential).ok()?;
    if token.is_empty() {
        return None;
    }
    let client = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .build()
        .ok()?;
    let member = Member::Agent;
    let expected = Assignment {
        member,
        agent: id(&agent)?,
        run: id(&run)?,
        attempt: attempt_id,
    };
    let reply: Handoff = poll(
        &client,
        &url,
        &token,
        &serde_json::json!({"op":"handoff","run":run,"agent":agent,"attempt":attempt}),
        Duration::from_secs(45),
    )?;
    if reply.member != "agent" {
        return None;
    }
    let issued = Assignment {
        member,
        agent: id(&reply.agent)?,
        run: id(&reply.run)?,
        attempt: id(&reply.attempt)?,
    };
    drop(client);
    if reply.public_key.is_empty()
        || reply.workload_token.is_empty()
        || !admit(
            expected,
            issued,
            reply.settings.uid,
            reply.settings.gid,
            seal_process(),
        )
    {
        return None;
    }
    let mut child = Command::new(path);
    child
        .args(args)
        .env_clear()
        .env(endpoint, address)
        .env(credential, token)
        .env("RUN_ID", &run)
        .env("GROVE_RUN_ID", run)
        .env("GROVE_AGENT_ID", agent)
        .env("GROVE_IDENTITY_PUBLIC_KEY", reply.public_key)
        .env("GROVE_WORKLOAD_TOKEN", reply.workload_token);
    if let Some(path) = env::var_os("PATH") {
        child.env("PATH", path);
    }
    reply.settings.apply(&mut child)?;
    Some(child)
}

fn main() {
    let Some(mut cmd) = prepare() else {
        eprintln!("grove-init: assignment unavailable or invalid");
        std::process::exit(125)
    };
    let err = cmd.exec();
    eprintln!("grove-init: exec failed ({:?})", err.kind());
    std::process::exit(126)
}

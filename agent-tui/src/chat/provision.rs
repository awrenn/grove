//! Offline first-device enrollment and independent, namespaced Kubernetes access.
use super::*;
use k8s_openapi::api::rbac::v1::{Role, RoleBinding};
use kube::{
    Api,
    api::{DeleteParams, PostParams, Preconditions},
};

const ROLE: &str = "grove-transport";
const GROUP: &str = "rbac.authorization.k8s.io";

fn valid(user: &str) -> Result<()> {
    ensure!(
        (1..=64).contains(&user.len())
            && user
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c)),
        "Invalid Grove username"
    );
    Ok(())
}
fn digest(s: &str) -> String {
    format!("{:x}", Sha256::digest(s.as_bytes()))
}

pub(super) fn offline(dir: &Path, ctx: &str, ns: &str, user: &str) -> Result<()> {
    valid(user)?;
    ensure!(!dir.join("identity.json").try_exists()?, "Already enrolled");
    let path = dir.join("pending.json");
    if !path.try_exists()? {
        let csr = request(dir)?;
        let body =
            json!({"request":digest(&csr),"offline":user,"context":ctx,"namespace":ns,"csr":csr});
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(&serde_json::to_vec(&body)?)?;
        tmp.as_file().sync_all()?;
        tmp.persist_noclobber(&path)?;
    }
    let p: Value = serde_json::from_slice(&fs::read(path)?)?;
    ensure!(
        p["offline"] == user && p["context"] == ctx && p["namespace"] == ns,
        "Another enrollment is pending"
    );
    eprintln!("Verify request {} with the administrator", p["request"]);
    println!(
        "{}",
        json!({"username":user,"namespace":ns,"csr":p["csr"],"request":p["request"]})
    );
    Ok(())
}

fn checked<'a>(p: &'a Value, user: &str, ns: &str) -> Result<&'a str> {
    let csr = p["csr"].as_str().context("Missing CSR")?;
    ensure!(
        p["username"] == user && p["namespace"] == ns && p["request"] == digest(csr),
        "Wrong username, namespace or CSR fingerprint"
    );
    Ok(csr)
}

fn resources(user: &str, subject: &str) -> Result<(Role, RoleBinding)> {
    valid(user)?;
    ensure!(
        !subject.trim().is_empty()
            && subject.trim() == subject
            && !subject.starts_with("system:")
            && !subject.chars().any(char::is_control),
        "Expected an existing human Kubernetes username"
    );
    let role = serde_json::from_value(json!({"metadata":{"name":ROLE},"rules":[
        {"apiGroups":["discovery.k8s.io"],"resources":["endpointslices"],"verbs":["list"]},
        {"apiGroups":[""],"resources":["configmaps"],"resourceNames":["grove-gateway"],"verbs":["get"]},
        {"apiGroups":[""],"resources":["pods/portforward"],"verbs":["create","get"]},

    ]}))?;
    let binding = serde_json::from_value(json!({
        "metadata":{"name":format!("grove-user-{}",digest(user)),"annotations":{("workloads.grove/user"):user}},
        "roleRef":{"apiGroup":GROUP,"kind":"Role","name":ROLE},
        "subjects":[{"kind":"User","apiGroup":GROUP,"name":subject}]
    }))?;
    Ok((role, binding))
}

async fn bind(
    client: kube::Client,
    ns: &str,
    role: Role,
    b: RoleBinding,
    grant: bool,
) -> Result<()> {
    let roles: Api<Role> = Api::namespaced(client.clone(), ns);
    let bindings: Api<RoleBinding> = Api::namespaced(client, ns);
    let name = b.metadata.name.as_deref().unwrap();
    let old = bindings.get_opt(name).await?;
    if let Some(x) = &old {
        ensure!(
            x.role_ref == b.role_ref
                && x.subjects == b.subjects
                && x.metadata
                    .annotations
                    .as_ref()
                    .and_then(|a| a.get("workloads.grove/user"))
                    == b.metadata
                        .annotations
                        .as_ref()
                        .and_then(|a| a.get("workloads.grove/user")),
            "Refusing to modify a different role binding"
        );
    }
    if grant {
        if let Some(r) = roles.get_opt(ROLE).await? {
            ensure!(
                r.rules == role.rules,
                "Existing Grove role differs from requested permissions"
            );
        } else {
            roles.create(&PostParams::default(), &role).await?;
        }
        if old.is_none() {
            bindings.create(&PostParams::default(), &b).await?;
        }
    } else if let Some(x) = old {
        bindings
            .delete(
                name,
                &DeleteParams {
                    preconditions: Some(Preconditions {
                        uid: x.metadata.uid,
                        resource_version: x.metadata.resource_version,
                    }),
                    ..Default::default()
                },
            )
            .await?;
    }
    Ok(())
}
// Use only an explicitly selected administrator CLI or gateway wrapper.
// The operator has no dependency on workstation OpenShell configuration.
fn workspace(user: &str, workspace: &str, program: &str) -> Result<()> {
    ensure!(
        !workspace.is_empty() && !workspace.starts_with('-'),
        "Invalid OpenShell workspace"
    );
    let run = |action: &str, extra: &[&str]| -> Result<Vec<u8>> {
        let output = std::process::Command::new(program)
            .args(["workspace", "member", action, "--workspace", workspace])
            .args(extra)
            .stderr(std::process::Stdio::inherit())
            .output()
            .context("Run the administrator's OpenShell CLI")?;
        ensure!(output.status.success(), "OpenShell member {action} failed");
        Ok(output.stdout)
    };
    let human = format!("human:{user}");
    let list = || -> Result<bool> {
        let v: Value = serde_json::from_slice(&run("list", &["-o", "json"])?)?;
        Ok(v["members"]
            .as_array()
            .context("Missing workspace members")?
            .iter()
            .any(|m| m["subject"] == human))
    };
    if !list()? {
        run("add", &["--subject", &human, "--role", "user"])?;
        ensure!(list()?, "OpenShell did not confirm workspace membership");
    }
    println!("Verified {human} in OpenShell workspace {workspace}");
    Ok(())
}

pub(super) async fn manage(ctx: &str, ns: &str, args: &[String]) -> Result<()> {
    let a: Vec<_> = args.iter().map(String::as_str).collect();
    let (args, os) = match a.as_slice() {
        [args @ .., "--workspace", ws, "--openshell", program] => (args, Some((*ws, *program))),
        args => (args, None),
    };
    let (user, subject, file, grant) = match args {
        ["create", u, "--request", path, "--kube-user", s] => (*u, *s, Some(*path), true),
        ["rbac", action @ ("grant" | "revoke"), u, "--kube-user", s] => {
            (*u, *s, None, *action == "grant")
        }
        _ => bail!(
            "Expected users create NAME --request FILE --kube-user SUBJECT or users rbac grant|revoke NAME --kube-user SUBJECT"
        ),
    };
    ensure!(
        grant || os.is_none(),
        "Workspace enrollment requires create or grant"
    );
    let (role, binding) = resources(user, subject)?;
    let client = crate::events::kube_client(ctx).await?;
    let pods = crate::events::Operator::Cluster(
        Api::namespaced(client.clone(), ns),
        format!("kube:{ctx}/{ns}"),
    );
    let list = rpc(&pods, json!({"identity":"list"})).await?;
    let human = format!("human:{user}");
    let account = list
        .as_array()
        .context("Expected admin list")?
        .iter()
        .find(|x| x["user"] == human);
    if let Some(path) = file {
        ensure!(
            account.is_none(),
            "Account already exists. Use users rbac grant to provision Kubernetes access separately"
        );
        let p: Value = serde_json::from_slice(&fs::read(path)?)?;
        let csr = checked(&p, user, ns)?;
        let id = digest(csr);
        let state = rpc(&pods, json!({"identity":"collect","id":id})).await?;
        if state["state"] == "unknown" {
            let init = rpc(&pods, json!({"identity":"init","username":user,"csr":csr})).await?;
            ensure!(init["request"] == id, "Unexpected request ID");
        }
        let pending = rpc(&pods, json!({"identity":"pending"})).await?;
        ensure!(
            pending
                .as_array()
                .context("Expected pending requests")?
                .iter()
                .any(|x| x["user"] == human && x["request"] == id),
            "No matching first-device request"
        );
        rpc(&pods, json!({"identity":"approve","id":id})).await?;
        eprintln!(
            "Approved {human} ({id}). If Kubernetes provisioning fails, retry with users rbac grant."
        );
    } else if grant {
        ensure!(
            account.is_some_and(|x| x["suspended"] == 0),
            "Expected an active Grove account"
        );
    }
    bind(client, ns, role, binding, grant).await?;
    println!(
        "Kubernetes binding for {user} ({subject}) in {ctx}/{ns} {}",
        if grant { "present" } else { "removed" }
    );
    if let Some((ws, program)) = os {
        workspace(user,ws,program).context("Grove and RBAC are provisioned. Retry workspace enrollment with users rbac grant and the same workspace flags")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn refuses_foreign_binding_and_guards_delete() -> Result<()> {
        use http_body_util::BodyExt;
        use hyper::{Request, Response};
        use kube::client::Body;
        let (role, mut binding) = resources("alice", "alice@example.org")?;
        binding.metadata.uid = Some("uid".into());
        binding.metadata.resource_version = Some("21".into());
        let expected = binding.clone();
        let deleted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = deleted.clone();
        let client = kube::Client::new(
            tower::service_fn(move |req: Request<Body>| {
                let expected = expected.clone();
                let flag = flag.clone();
                async move {
                    assert!(req.uri().path().starts_with("/apis/rbac.authorization.k8s.io/v1/namespaces/test/rolebindings/grove-user-"));
                    if req.method() == "DELETE" {
                        let payload: Value = serde_json::from_slice(
                            &req.into_body().collect().await.unwrap().to_bytes(),
                        )
                        .unwrap();
                        assert_eq!(
                            payload["preconditions"],
                            json!({"resourceVersion":"21","uid":"uid"})
                        );
                        flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    } else {
                        assert_eq!(req.method(), "GET");
                    }
                    Ok::<_, std::convert::Infallible>(Response::new(Body::from(
                        serde_json::to_vec(&expected).unwrap(),
                    )))
                }
            }),
            "other",
        );
        let (_, foreign) = resources("alice", "bob@example.org")?;
        assert!(
            bind(client.clone(), "test", role.clone(), foreign, false)
                .await
                .is_err()
        );
        assert!(!deleted.load(std::sync::atomic::Ordering::SeqCst));
        bind(client, "test", role, binding, false).await?;
        assert!(deleted.load(std::sync::atomic::Ordering::SeqCst));
        Ok(())
    }
    #[test]
    #[cfg(unix)]
    fn workspace_checks_membership_before_and_after_add() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("gateway");
        fs::write(
            &file,
            r#"#!/bin/sh
set -eu
state="$0.member"
case "$*" in
  "workspace member list --workspace example -o json")
    if test -f "$state"; then echo '{"members":[{"subject":"human:alice","role":"user"}]}'; else echo '{"members":[]}'; fi ;;
  "workspace member add --workspace example --subject human:alice --role user")
    test ! -f "$state" && touch "$state" ;;
  *) exit 1 ;;
esac
"#,
        )?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o700))?;
        workspace("alice", "example", file.to_str().unwrap())?;
        workspace("alice", "example", file.to_str().unwrap())?;
        Ok(())
    }
    #[test]
    fn offline_request_reprints_without_regenerating_key() -> Result<()> {
        let d = tempfile::tempdir()?;
        offline(d.path(), "local", "grove", "alice")?;
        let read = || fs::read(d.path().join("pending.json"));
        let first = read()?;
        offline(d.path(), "local", "grove", "alice")?;
        assert_eq!(first, read()?);
        assert!(offline(d.path(), "local", "grove", "bob").is_err());
        let mut p: Value = serde_json::from_slice(&first)?;
        p["username"] = json!("alice");
        checked(&p, "alice", "grove")?;
        assert!(checked(&p, "bob", "grove").is_err());
        assert!(checked(&p, "alice", "other").is_err());
        p["csr"] = json!("changed");
        assert!(checked(&p, "alice", "grove").is_err());
        Ok(())
    }
    #[test]
    fn only_platform_role_and_explicit_human_subject() -> Result<()> {
        let (r, b) = resources("alice", "alice@example.org")?;
        assert_eq!(b.subjects.unwrap()[0].name, "alice@example.org");
        assert_eq!(b.role_ref.kind, "Role");
        let rules = serde_json::to_string(&r)?;
        for resource in [
            "secrets",
            "agents.grove",
            "patch",
            "update",
            "delete",
            "\"pods\"",
        ] {
            assert!(!rules.contains(resource));
        }
        assert!(rules.contains("pods/portforward"));
        assert!(rules.contains(r#""resourceNames":["grove-gateway"]"#));
        assert!(resources("alice", "system:anonymous").is_err());
        Ok(())
    }
}

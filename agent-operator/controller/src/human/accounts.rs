use super::*;
use agent_operator::identity::{approve, Approval};
use rusqlite::OptionalExtension;

pub(super) fn field<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str()
        .filter(|s| !s.is_empty())
        .context("missing field")
}
pub(super) fn user(v: &Value) -> Result<String> {
    let u = field(v, "username")?;
    ensure!(
        u.len() <= 64
            && u.bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"-_.".contains(&c)),
        "invalid username"
    );
    Ok(format!("human:{u}"))
}
pub(super) fn audit(
    c: &Connection,
    actor: &str,
    device: &str,
    action: &str,
    target: &str,
    subject: &str,
) -> Result<()> {
    c.execute(
        "INSERT INTO identity_events(actor,device,action,target,subject) VALUES(?,?,?,?,?)",
        params![actor, device, action, target, subject],
    )?;
    Ok(())
}
pub(super) fn init_schema(c: &Connection) -> Result<()> {
    let tx = c.unchecked_transaction()?;
    tx.execute_batch("
    CREATE TABLE IF NOT EXISTS grove_users(human TEXT PRIMARY KEY,admin INTEGER NOT NULL DEFAULT 0,suspended INTEGER NOT NULL DEFAULT 0);
    CREATE TABLE IF NOT EXISTS enrollment(id TEXT PRIMARY KEY,human TEXT NOT NULL,csr TEXT NOT NULL,first_device INTEGER NOT NULL,created INTEGER DEFAULT(unixepoch()),state TEXT DEFAULT 'pending',bundle TEXT);
    CREATE TABLE IF NOT EXISTS identity_events(id INTEGER PRIMARY KEY,at INTEGER DEFAULT(unixepoch()),actor TEXT,device TEXT,action TEXT,target TEXT,subject TEXT);
    CREATE TABLE IF NOT EXISTS identity_bootstrap(id INTEGER PRIMARY KEY CHECK(id=1),human TEXT NOT NULL);
    CREATE INDEX IF NOT EXISTS identity_boundaries ON identity_events(subject,id) WHERE action IN ('disconnect','suspend','resume','revoke');
    CREATE TRIGGER IF NOT EXISTS identity_events_no_update BEFORE UPDATE ON identity_events BEGIN SELECT RAISE(ABORT,'immutable'); END;
    CREATE TRIGGER IF NOT EXISTS identity_events_no_delete BEFORE DELETE ON identity_events BEGIN SELECT RAISE(ABORT,'immutable'); END;")?;
    roots::initialize(&tx)?;
    tx.commit()?;
    Ok(())
}
fn sign(c: &Connection, id: &str, h: &str, csr: &str, actor: &str, device: &str) -> Result<Value> {
    let bundle = issue(c, h.strip_prefix("human:").context("invalid account")?, csr)?;
    ensure!(
        c.execute(
            "UPDATE enrollment SET state='approved',bundle=? WHERE id=? AND state='pending'",
            params![bundle.to_string(), id]
        )? == 1,
        "request closed"
    );
    audit(c, actor, device, "approve", id, h)?;
    audit(c, actor, device, "issue", field(&bundle, "fingerprint")?, h)?;
    Ok(bundle)
}
#[cfg(test)]
pub(super) fn handle(
    c: &Connection,
    device: Option<&str>,
    req: Value,
    bootstrap: Option<&str>,
) -> Result<Value> {
    authorized(false, c, device, req, bootstrap)
}
pub(super) fn authorized(
    granted: bool,
    c: &Connection,
    device: Option<&str>,
    req: Value,
    bootstrap: Option<&str>,
) -> Result<Value> {
    let tx = c.unchecked_transaction()?;
    let op = field(&req, "identity")?;
    let authenticated = device.is_some();
    let device = device.unwrap_or_default();
    let actor = if authenticated {
        principal(&tx, device)?
    } else {
        String::new()
    };
    let admin = authenticated
        && (granted
            || tx.query_row(
                "SELECT admin FROM grove_users WHERE human=?",
                [&actor],
                |r| r.get::<_, bool>(0),
            )?);
    let initialized = tx.prepare("SELECT 1 FROM identity_bootstrap")?.exists([])?;
    let id = req["id"].as_str().unwrap_or_default();
    let out = match op {
        "init" if !authenticated => {
            let h = user(&req)?;
            let csr = field(&req, "csr")?;
            ensure!(csr.len() <= 16384, "CSR too large");
            CertificateSigningRequestParams::from_pem(csr)?;
            let exists = tx
                .prepare("SELECT 1 FROM grove_users WHERE human=?")?
                .exists([&h])?;
            let b = req["bootstrap"].as_str();
            if b.is_some() {
                let valid = bootstrap.is_some_and(|s| s.len() >= 32 && Some(s) == b);
                ensure!(
                    approve(
                        initialized,
                        valid,
                        false,
                        false,
                        exists,
                        false,
                        true,
                        Approval::Bootstrap
                    ) && !tx.prepare("SELECT 1 FROM grove_users")?.exists([])?,
                    "bootstrap unavailable"
                );
            }
            let key = fingerprint(csr.as_bytes());
            tx.execute("UPDATE enrollment SET state='expired',csr='' WHERE state='pending' AND created<=unixepoch()-86400",[])?;
            ensure!(
                tx.query_row(
                    "SELECT count(*) FROM enrollment WHERE state='pending'",
                    [],
                    |r| r.get::<_, i64>(0)
                )? < 1024,
                "too many pending requests"
            );
            tx.execute(
                "INSERT INTO enrollment(id,human,csr,first_device) VALUES(?,?,?,?)",
                params![key, h, csr, !exists],
            )?;
            audit(&tx, "applicant", "", "request", &key, &h)?;
            if b.is_some() {
                tx.execute("INSERT INTO identity_bootstrap VALUES(1,?)", [&h])?;
                tx.execute("INSERT INTO grove_users(human,admin) VALUES(?,1)", [&h])?;
                audit(&tx, "deployment", "", "bootstrap", &h, &h)?;
                sign(&tx, &key, &h, csr, "bootstrap", "")?;
            }
            json!({"request":key})
        }
        "collect" if !authenticated => {
            // The response contains only public certificates. The client verifies
            // that the returned certificate matches its locally generated key.
            let (state,bundle)=tx.query_row("SELECT CASE WHEN state='pending' AND created<=unixepoch()-86400 THEN 'expired' ELSE state END,bundle FROM enrollment WHERE id=?",[id],|r|Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?))).optional()?.unwrap_or(("unknown".into(),None));
            if let Some(bundle) = bundle {
                serde_json::from_str(&bundle)?
            } else {
                json!({"state":state})
            }
        }
        _ if !authenticated => anyhow::bail!("certificate required"),
        "status" => json!({"user":actor,"admin":admin,"device":device}),
        "approve" | "reject" => {
            let (h,csr,first):(String,String,bool)=tx.query_row("SELECT human,csr,first_device FROM enrollment WHERE id=? AND state='pending' AND created>unixepoch()-86400",[id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
            let existing = tx
                .prepare("SELECT 1 FROM grove_users WHERE human=?")?
                .exists([&h])?;
            ensure!(
                approve(
                    initialized,
                    false,
                    true,
                    admin,
                    existing,
                    actor == h,
                    true,
                    if first {
                        Approval::NewUser
                    } else {
                        Approval::Device
                    }
                ),
                "unauthorized approval"
            );
            if op == "approve" {
                if first {
                    tx.execute("INSERT INTO grove_users(human) VALUES(?)", [&h])?;
                    tx.execute("UPDATE enrollment SET state='rejected',csr='' WHERE human=? AND first_device AND id<>? AND state='pending'",params![h,id])?;
                }
                sign(&tx, id, &h, &csr, &actor, device)?;
            } else {
                tx.execute(
                    "UPDATE enrollment SET state='rejected',csr='' WHERE id=?",
                    [id],
                )?;
                audit(&tx, &actor, device, op, id, &h)?;
            }
            json!({"request":id,"action":op})
        }
        "renew" => {
            let csr = field(&req, "csr")?;
            ensure!(csr.len() <= 16384, "invalid CSR");
            let bundle = issue(&tx, &actor[6..], csr)?;
            tx.execute("INSERT INTO enrollment(id,human,csr,first_device,state,bundle) VALUES(?,?,'',0,'approved',?)",params![fingerprint(csr.as_bytes()),actor,bundle.to_string()])?;
            revoke(&tx, device)?;
            audit(&tx, &actor, device, "revoke", device, &actor)?;
            audit(
                &tx,
                &actor,
                device,
                "renew",
                field(&bundle, "fingerprint")?,
                &actor,
            )?;
            bundle
        }
        "revoke" => {
            ensure!(
                tx.prepare("SELECT 1 FROM messaging_clients WHERE fingerprint=? AND human=?")?
                    .exists([id, &actor])?,
                "foreign device"
            );
            revoke(&tx, id)?;
            audit(&tx, &actor, device, op, id, &actor)?;
            json!({"revoked":id})
        }
        "disconnect" if admin => {
            let h = user(&req)?;
            ensure!(
                tx.prepare("SELECT 1 FROM grove_users WHERE human=?")?
                    .exists([&h])?,
                "invalid user"
            );
            audit(&tx, &actor, device, op, &h, &h)?;
            json!({"user":h,"action":op})
        }
        "suspend" | "resume" if admin => {
            let h = user(&req)?;
            ensure!(
                h != actor
                    && tx.execute(
                        "UPDATE grove_users SET suspended=? WHERE human=?",
                        params![op == "suspend", h]
                    )? == 1,
                "invalid user"
            );
            audit(&tx, &actor, device, op, &h, &h)?;
            json!({"user":h,"action":op})
        }
        _ => {
            let sql=match op{
                "pending" if admin=>"SELECT json_object('request',id,'user',human,'created',created) FROM enrollment WHERE first_device AND state='pending' AND created>unixepoch()-86400 AND human NOT IN(SELECT human FROM grove_users) AND ?1 IS NOT NULL",
                "requests"=>"SELECT json_object('request',id,'created',created) FROM enrollment WHERE human=?1 AND NOT first_device AND state='pending' AND created>unixepoch()-86400",
                "devices"=>"SELECT json_object('device',fingerprint,'issued',issued,'revoked',revoked) FROM messaging_clients WHERE human=?1",
                "list" if admin=>"SELECT json_object('user',human,'admin',admin,'suspended',suspended) FROM grove_users WHERE ?1 IS NOT NULL",
                "history"|"audit"=>{ensure!(op=="history"||admin,"admin only");"SELECT json_object('at',at,'actor',actor,'device',device,'action',action,'target',target,'subject',subject) FROM identity_events WHERE subject=?1 OR ?1='' ORDER BY id DESC LIMIT 500"},
                _=>anyhow::bail!("invalid operation")
            };
            let mut q = tx.prepare(sql)?;
            let mut rows = q.query([if op == "audit" { "" } else { &actor }])?;
            let mut items = Vec::new();
            while let Some(row) = rows.next()? {
                items.push(serde_json::from_str::<Value>(&row.get::<_, String>(0)?)?);
            }
            Value::Array(items)
        }
    };
    tx.commit()?;
    Ok(out)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lifecycle() -> Result<()> {
        let c = Connection::open_in_memory()?;
        initialize(&c)?;
        let csr = || {
            CertificateParams::default()
                .serialize_request(&KeyPair::generate().unwrap())
                .unwrap()
                .pem()
                .unwrap()
        };
        let secret = "a".repeat(40);
        let init = |name: &str, b: Option<&str>| {
            handle(
                &c,
                None,
                json!({"identity":"init","username":name,"bootstrap":b,"csr":csr()}),
                Some(&secret),
            )
        };
        let collect = |x: &Value| {
            handle(
                &c,
                None,
                json!({"identity":"collect","id":x["request"]}),
                None,
            )
        };
        let approve = |a: &Value, x: &Value| {
            handle(
                &c,
                a["fingerprint"].as_str(),
                json!({"identity":"approve","id":x["request"]}),
                None,
            )
        };
        let root = collect(&init("root", Some(&secret))?)?;
        assert!(init("other", Some(&secret)).is_err());
        let request = init("alice", None)?;
        approve(&root, &request)?;
        assert!(approve(&root, &request).is_err());
        let alice = collect(&request)?;
        let bob = init("bob", None)?;
        assert!(approve(&alice, &bob).is_err());
        let laptop = init("alice", None)?;
        assert!(approve(&root, &laptop).is_err());
        approve(&alice, &laptop)?;
        let d = collect(&laptop)?;
        let aid = alice["fingerprint"].as_str();
        handle(
            &c,
            aid,
            json!({"identity":"revoke","id":d["fingerprint"]}),
            None,
        )?;
        assert!(principal(&c, field(&d, "fingerprint")?).is_err());
        assert!(handle(
            &c,
            aid,
            json!({"identity":"revoke","id":root["fingerprint"]}),
            None
        )
        .is_err());
        initialize(&c)?;
        assert!(init("second", Some(&secret)).is_err());
        assert_eq!(
            handle(&c, aid, json!({"identity":"status"}), None)?["admin"],
            false
        );
        let renewal = csr();
        let renewed = handle(&c, aid, json!({"identity":"renew","csr":renewal}), None)?;
        assert!(principal(&c, aid.unwrap()).is_err());
        assert_eq!(
            handle(
                &c,
                None,
                json!({"identity":"collect","id":fingerprint(renewal.as_bytes())}),
                None
            )?,
            renewed
        );
        assert!(c.execute("DELETE FROM identity_events", []).is_err());
        Ok(())
    }
}

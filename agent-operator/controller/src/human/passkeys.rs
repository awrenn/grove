//! Discoverable WebAuthn credentials. Only public options and a random handle
//! leave the operator. Verification state lives in the one-use challenge store.
use super::*;
use accounts::field;
use agent_operator::identity::RootKind;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use webauthn_rs::prelude::{Passkey, Url, Uuid, WebauthnBuilder};

pub(super) fn handle(db: &Connection, device: Option<&str>, req: &Value) -> Result<Value> {
    let origin = std::env::var("GROVE_PASSKEY_ORIGIN")?;
    ceremony(db, device, req, &origin)
}

fn ceremony(db: &Connection, device: Option<&str>, req: &Value, origin: &str) -> Result<Value> {
    let url = Url::parse(origin)?;
    ensure!(
        url.scheme() == "https" && url.origin().ascii_serialization() == origin,
        "invalid passkey origin"
    );
    let web = WebauthnBuilder::new(url.domain().context("RP domain")?, &url)?
        .rp_name("Grove")
        .build()?;
    let op = field(req, "identity")?;
    let begin = |purpose: &str, state: Value| {
        roots::challenge(
            db,
            json!({"purpose":purpose,"device":device,"origin":origin,"state":state}),
        )
    };
    let finish = |purpose: &str| -> Result<Value> {
        let mut stored = roots::take(db, field(req, "challenge")?)?;
        ensure!(
            stored["purpose"] == purpose
                && stored["device"] == json!(device)
                && stored["origin"] == origin,
            "wrong challenge"
        );
        Ok(stored["state"].take())
    };
    match op {
        "register-passkey" | "link-passkey" => {
            let d = device.context("sign in first")?;
            let human = principal(db, d)?;
            if op == "register-passkey" {
                db.execute(
                    "INSERT OR IGNORE INTO passkey_handles VALUES(?,?)",
                    params![human, Uuid::new_v4().to_string()],
                )?;
                let handle: String = db.query_row(
                    "SELECT handle FROM passkey_handles WHERE human=?",
                    [&human],
                    |r| r.get(0),
                )?;
                let mut q = db.prepare(
                    "SELECT lookup FROM human_roots
                     WHERE human=? AND kind='passkey' AND revoked IS NULL LIMIT 33",
                )?;
                let ids = q
                    .query_map([&human], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                ensure!(ids.len() < 32, "passkey limit");
                let exclude = ids
                    .iter()
                    .map(|s| B64.decode(s).map(Into::into))
                    .collect::<Result<Vec<_>, _>>()?;
                let (options, state) = web.start_passkey_registration(
                    Uuid::parse_str(&handle)?,
                    &human,
                    &human,
                    Some(exclude),
                )?;
                let mut options = serde_json::to_value(options.public_key)?;
                options["authenticatorSelection"]["residentKey"] = json!("required");
                options["authenticatorSelection"]["requireResidentKey"] = json!(true);
                let challenge = begin("register", serde_json::to_value(state)?)?;
                return Ok(json!({"publicKey":options,"challenge":challenge}));
            }
            let state = serde_json::from_value(finish("register")?)?;
            let key = web.finish_passkey_registration(
                &serde_json::from_value(req["credential"].clone())?,
                &state,
            )?;
            let tx = db.unchecked_transaction()?;
            let count: i64 = tx.query_row(
                "SELECT count(*) FROM human_roots
                 WHERE human=? AND kind='passkey' AND revoked IS NULL",
                [&human],
                |r| r.get(0),
            )?;
            ensure!(count < 32, "passkey limit");
            let id = roots::add(
                &tx,
                &human,
                d,
                &human,
                "passkey",
                &B64.encode(key.cred_id()),
                0,
            )?;
            tx.execute(
                "INSERT INTO passkeys VALUES(?,?)",
                params![id, serde_json::to_string(&key)?],
            )?;
            tx.commit()?;
            Ok(json!({"id":id}))
        }
        "challenge-passkey" if device.is_none() => {
            let (options, state) = web.start_discoverable_authentication()?;
            let challenge = begin("sign-in", serde_json::to_value(state)?)?;
            let mut reply = json!({"challenge":challenge,"publicKey":options.public_key});
            if let Some(port) = req.get("port") {
                let port = port
                    .as_u64()
                    .filter(|p| (1024..=65535).contains(p))
                    .context("callback port")?;
                let state = roots::random()?;
                // Never send the private challenge handle or session to the browser.
                let nonce = field(&reply["publicKey"], "challenge")?;
                reply["url"] = json!(format!("{origin}/#cli={port}&state={state}&nonce={nonce}"));
                reply["state"] = json!(state);
            }
            Ok(reply)
        }
        "login-passkey" if device.is_none() => {
            let state = serde_json::from_value(finish("sign-in")?)?;
            let assertion = serde_json::from_value(req["credential"].clone())?;
            let (handle, lookup) = web.identify_discoverable_authentication(&assertion)?;
            let tx = db.unchecked_transaction()?;
            let (id, data): (String, String) = tx.query_row(
                "SELECT id,data FROM human_roots JOIN passkeys ON root=id
                 JOIN passkey_handles USING(human)
                 WHERE kind='passkey' AND lookup=? AND revoked IS NULL AND handle=?",
                params![B64.encode(lookup), handle.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let mut key: Passkey = serde_json::from_str(&data)?;
            let result = web.finish_discoverable_authentication_v2(&assertion, state, &key)?;
            if key.update_credential(&result) == Some(true) {
                tx.execute(
                    "UPDATE passkeys SET data=? WHERE root=?",
                    params![serde_json::to_string(&key)?, id],
                )?;
            }
            let session = sessions::issue(&tx, &id, RootKind::Passkey)?;
            tx.commit()?;
            Ok(session)
        }
        _ => anyhow::bail!("invalid passkey request"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::human::tests::{bootstrap_admin, enroll};

    #[test]
    fn registration_bound_to_credential_and_origin() -> Result<()> {
        let db = Connection::open_in_memory()?;
        let (_, admin) = bootstrap_admin(&db)?;
        let (_, other) = enroll(&db, "other")?;
        let origin = "https://grove.example.org";
        let begin = json!({"identity":"register-passkey"});
        assert!(ceremony(&db, None, &begin, origin).is_err());
        assert!(ceremony(&db, Some(&admin), &begin, "http://grove.example.org").is_err());
        for (id, site) in [(&other, origin), (&admin, "https://else.example.org")] {
            let options = ceremony(&db, Some(&admin), &begin, origin)?;
            assert_eq!(
                options["publicKey"]["authenticatorSelection"]["residentKey"],
                "required"
            );
            let finish = json!({"identity":"link-passkey","challenge":options["challenge"]});
            let error = ceremony(&db, Some(id), &finish, site).unwrap_err();
            assert_eq!(error.to_string(), "wrong challenge");
            assert!(roots::take(&db, field(&options, "challenge")?).is_err());
        }
        Ok(())
    }
}

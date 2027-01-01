//! Authorization code flow for a configured public native client. No provider
//! access tokens, email addresses or group claims are used as Grove identity.
use super::*;
use accounts::field;
use openidconnect::{
    core::{CoreAuthenticationFlow, CoreClient, CoreProviderMetadata},
    AuthorizationCode, ClientId, CsrfToken, IssuerUrl, Nonce, PkceCodeChallenge, PkceCodeVerifier,
    RedirectUrl, TokenResponse,
};

fn provider(name: &str) -> Result<(String, String)> {
    let providers: Value = serde_json::from_str(&std::env::var("GROVE_OIDC_PROVIDERS")?)?;
    let entry = &providers[name];
    let issuer = field(entry, "issuer")?;
    let url = reqwest::Url::parse(issuer)?;
    ensure!(
        url.scheme() == "https"
            || (url.scheme() == "http"
                && url.host_str() == Some("127.0.0.1")
                && entry["allowLoopbackHttp"] == true),
        "insecure issuer"
    );
    Ok((issuer.into(), field(entry, "clientId")?.into()))
}
fn binding(issuer: &str, sub: &str) -> Result<String> {
    ensure!(!sub.is_empty() && sub.len() <= 255, "invalid subject");
    Ok(serde_json::to_string(&(issuer, sub))?)
}

async fn oidc(app: &App, req: &Value, device: Option<&str>) -> Result<(Option<Value>, String)> {
    let op = field(req, "identity")?;
    let (issuer, id) = provider(field(req, "provider")?)?;
    if op == "credential-add" {
        return Ok((None, binding(&issuer, field(req, "subject")?)?));
    }
    let begin = op == "challenge-oidc";
    let challenge = if begin {
        Value::Null
    } else {
        let value = roots::take(app.db.lock().await.connection(), field(req, "challenge")?)?;
        ensure!(
            value["issuer"] == issuer
                && value["client"] == id
                && value["state"] == field(req, "state")?
                && value["device"] == json!(device)
                && value["username"] == req["username"],
            "wrong login challenge"
        );
        value
    };
    let redirect = if begin {
        let port = req["port"]
            .as_u64()
            .filter(|p| (1024..=65535).contains(p))
            .context("callback port")?;
        format!("http://127.0.0.1:{port}/callback")
    } else {
        field(&challenge, "redirect")?.to_owned()
    };
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(6))
        .build()?;
    let metadata =
        CoreProviderMetadata::discover_async(IssuerUrl::new(issuer.clone())?, &http).await?;
    let client = CoreClient::from_provider_metadata(metadata, ClientId::new(id.clone()), None)
        .set_redirect_uri(RedirectUrl::new(redirect.clone())?);
    if begin {
        let (pkce, verifier) = PkceCodeChallenge::new_random_sha256();
        let (url, state, nonce) = client
            .authorize_url(
                CoreAuthenticationFlow::AuthorizationCode,
                CsrfToken::new_random,
                Nonce::new_random,
            )
            .set_pkce_challenge(pkce)
            .url();
        let secret = roots::challenge(
            app.db.lock().await.connection(),
            json!({
                "client":id,"issuer":issuer,"state":state.secret(),"nonce":nonce.secret(),
                "pkce":verifier.secret(),"redirect":redirect,"device":device,"username":req["username"]
            }),
        )?;
        return Ok((
            Some(json!({"url":url.as_str(),"state":state.secret(),"challenge":secret})),
            String::new(),
        ));
    }
    let tokens = client
        .exchange_code(AuthorizationCode::new(field(req, "code")?.to_owned()))?
        .set_pkce_verifier(PkceCodeVerifier::new(field(&challenge, "pkce")?.to_owned()))
        .request_async(&http)
        .await?;
    let claims = tokens.id_token().context("missing id_token")?.claims(
        &client.id_token_verifier(),
        &Nonce::new(field(&challenge, "nonce")?.into()),
    )?;
    Ok((None, binding(&issuer, claims.subject().as_str())?))
}

pub(super) async fn handle(
    app: &App,
    req: &Value,
    device: Option<&str>,
    admin: bool,
) -> Result<Value> {
    let op = field(req, "identity")?;
    let proof = if op.ends_with("-oidc") || (op == "credential-add" && req["kind"] == "oidc") {
        let (begin, proof) = oidc(app, req, device).await?;
        if let Some(response) = begin {
            return Ok(response);
        }
        Some(proof)
    } else {
        None
    };
    roots::action(app.db.lock().await.connection(), device, admin, req, proof)
}

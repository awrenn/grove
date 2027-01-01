//! Infrastructure OIDC discovery and agent public keys.
use super::*;
use axum::{routing::get, Json, Router};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use ring::{
    rand::SystemRandom,
    signature::{EcdsaKeyPair, KeyPair as _, ECDSA_P256_SHA256_FIXED_SIGNING},
};

pub(super) fn signing_key(db: &Connection) -> Result<EcdsaKeyPair> {
    let rng = SystemRandom::new();
    db.execute_batch("CREATE TABLE IF NOT EXISTS grove_signer(id INTEGER PRIMARY KEY CHECK(id=1),secret BLOB NOT NULL);")?;
    if !db.prepare("SELECT 1 FROM grove_signer")?.exists([])? {
        let key = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
            .map_err(|_| anyhow::anyhow!("JWT key generation failed"))?;
        db.execute("INSERT INTO grove_signer VALUES(1,?)", [key.as_ref()])?;
    }
    let bytes: Vec<u8> = db.query_row("SELECT secret FROM grove_signer", [], |r| r.get(0))?;
    EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &bytes, &rng)
        .map_err(|_| anyhow::anyhow!("Invalid signing key"))
}
pub(crate) fn jwk(key: &EcdsaKeyPair) -> Value {
    let bytes = key.public_key().as_ref();
    json!({"alg":"ES256","use":"sig","kty":"EC","crv":"P-256","kid":fingerprint(bytes),
        "x":B64.encode(&bytes[1..33]),"y":B64.encode(&bytes[33..])})
}
struct Listener(tokio::net::TcpListener, TlsAcceptor);
impl axum::serve::Listener for Listener {
    type Io = tokio_rustls::server::TlsStream<tokio::net::TcpStream>;
    type Addr = std::net::SocketAddr;
    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (socket, addr) = axum::serve::Listener::accept(&mut self.0).await;
            // Bound abandoned upgrade leases even when a dead client sends no FIN.
            if std::env::var_os("GROVE_WAKE_IDLE_SECONDS").is_some() {
                let keepalive = socket2::TcpKeepalive::new()
                    .with_time(Duration::from_secs(60))
                    .with_interval(Duration::from_secs(15));
                if socket2::SockRef::from(&socket)
                    .set_tcp_keepalive(&keepalive)
                    .is_err()
                {
                    continue;
                }
            }
            if let Ok(Ok(io)) =
                tokio::time::timeout(Duration::from_secs(3), self.1.accept(socket)).await
            {
                return (io, addr);
            }
        }
    }
    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.0.local_addr()
    }
}
pub(crate) async fn serve(app: App) -> Result<()> {
    let Ok(issuer) = std::env::var("GROVE_ISSUER") else {
        return std::future::pending().await;
    };
    ensure!(
        issuer.starts_with("https://") && !issuer.ends_with('/'),
        "invalid issuer"
    );
    let key = signing_key(app.db.lock().await.connection())?;
    let keys = json!({"keys":[jwk(&key)]});
    let metadata = json!({"issuer":issuer,"jwks_uri":format!("{issuer}/jwks"),"id_token_signing_alg_values_supported":["ES256"]});
    let state = app.clone();
    let router = Router::new()
        .route(
            "/agents/{uid}/jwks",
            get(
                move |axum::extract::Path(uid): axum::extract::Path<String>| async move {
                    let db = state.db.lock().await;
                    let spec = tokens::snapshot(db.connection(), &uid)
                        .map_err(|_| axum::http::StatusCode::SERVICE_UNAVAILABLE)?;
                    if spec.keys.is_empty() {
                        return Err(axum::http::StatusCode::NOT_FOUND);
                    }
                    Ok(Json(spec))
                },
            ),
        )
        .route(
            "/.well-known/openid-configuration",
            get(move || async move { Json(metadata) }),
        )
        .route("/jwks", get(move || async move { Json(keys) }));

    listen(router.merge(crate::sts::routes(app))).await
}
pub(super) fn acceptor() -> Result<TlsAcceptor> {
    server_tls("/issuer")
}
pub(super) fn server_tls(directory: &str) -> Result<TlsAcceptor> {
    let root = std::path::Path::new(directory);
    let chain = CertificateDer::pem_slice_iter(&std::fs::read(root.join("tls.crt"))?)
        .collect::<Result<Vec<_>, _>>()?;
    let key = tokio_rustls::rustls::pki_types::PrivateKeyDer::from_pem_file(root.join("tls.key"))?;
    #[allow(deprecated)]
    let tls = ServerConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(chain, key)?;
    Ok(TlsAcceptor::from(Arc::new(tls)))
}
pub(super) async fn listen(router: Router) -> Result<()> {
    let listener = Listener(
        tokio::net::TcpListener::bind("0.0.0.0:9443").await?,
        acceptor()?,
    );
    axum::serve(listener, router).await?;
    Ok(())
}
fn verify_gateway(config: &str) -> Result<()> {
    let doc: toml::Value = toml::from_str(config)?;
    let gateway = doc
        .get("openshell")
        .and_then(|s| s.get("gateway"))
        .context("missing gateway")?;
    ensure!(
        gateway
            .get("mtls_auth")
            .and_then(|a| a.get("enabled"))
            .and_then(|v| v.as_bool())
            == Some(true),
        "gateway must require mTLS"
    );
    let authenticated = gateway
        .get("enable_gateway_service_auth")
        .and_then(|v| v.as_bool())
        == Some(true);
    let serving = match gateway
        .get("enable_gateway_service_routing")
        .and_then(|v| v.as_bool())
    {
        Some(true) => authenticated,
        Some(false) => doc
            .get("openshell")
            .and_then(|s| s.get("supervisor"))
            .and_then(|s| s.get("app_listener"))
            .is_some_and(|listener| {
                listener.get("enabled").and_then(|v| v.as_bool()) == Some(true)
                    && listener
                        .get("base_url")
                        .and_then(|v| v.as_str())
                        .is_some_and(|url| url.starts_with("https://"))
            }),
        None => false,
    };
    ensure!(
        serving
            && gateway
                .get("auth")
                .and_then(|a| a.get("allow_unauthenticated_users"))
                .and_then(|v| v.as_bool())
                != Some(true),
        "gateway must require service authentication"
    );
    Ok(())
}
pub(crate) fn listener_enabled() -> Option<()> {
    if std::env::var("GROVE_WORKSPACE_ACCESS").as_deref() != Ok("enabled") {
        return None;
    }
    let config = std::fs::read_to_string("/gateway-config/gateway.toml").ok()?;
    verify_gateway(&config).ok()?;
    Some(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gateway_fails_closed() -> Result<()> {
        let config = r#"[openshell.gateway]
enable_gateway_service_routing=true
enable_gateway_service_auth=true
[openshell.gateway.mtls_auth]
enabled=true
"#;
        verify_gateway(config)?;
        let native = config
            .replace("service_routing=true", "service_routing=false")
            .replace("service_auth=true", "service_auth=false");
        assert!(verify_gateway(&native).is_err());
        let native=format!("{native}[openshell.supervisor.app_listener]\nenabled=true\nbase_url='https://app.test'\n");
        verify_gateway(&native)?;
        for invalid in [
            native.replace("service_routing=false", "service_routing=true"),
            native.replace("https://", "http://"),
            native.replace("mtls_auth]\nenabled=true", "mtls_auth]\nenabled=false"),
            native.replace(
                "app_listener]\nenabled=true",
                "app_listener]\nenabled=false",
            ),
            config.replace("service_auth=true", "service_auth=false"),
            config.replace("[openshell.gateway.mtls_auth]", "[other]"),
            format!("{native}[openshell.gateway.auth]\nallow_unauthenticated_users=true\n"),
        ] {
            assert!(verify_gateway(&invalid).is_err());
        }
        Ok(())
    }
}

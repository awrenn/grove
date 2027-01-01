//! Network clients use a TLS endpoint as their context. Never look up a
//! Kubernetes context or downgrade to a raw cluster read for these clients.
use crate::transport::Channel;
use anyhow::{Context, Result, ensure};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::{
    TlsConnector,
    rustls::{
        ClientConfig, RootCertStore,
        pki_types::{CertificateDer, ServerName, pem::PemObject},
    },
};

pub trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<S: AsyncRead + AsyncWrite + Send + Unpin> Stream for S {}
pub type Io = Box<dyn Stream>;

pub fn endpoint(context: &str) -> Option<&str> {
    context.strip_prefix("tls://")
}
fn address(endpoint: &str) -> Result<(&str, u16)> {
    let (host, port) = match endpoint.split_once(':') {
        Some((host, port)) => (host, port.parse::<u16>()?),
        None => (endpoint, 443),
    };
    ensure!(
        port != 0 && ServerName::try_from(host).is_ok(),
        "Expected gateway HOST[:PORT]"
    );
    Ok((host, port))
}
pub fn context(endpoint: &str) -> Result<String> {
    let (host, port) = address(endpoint)?;
    Ok(format!("tls://{host}:{port}"))
}

pub(crate) async fn connect(endpoint: &str, channel: Channel) -> Result<Io> {
    let (host, port) = address(endpoint)?;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let ca = std::env::var_os("GROVE_GATEWAY_CA")
            .map(std::fs::read)
            .transpose()
            .context("Read GROVE_GATEWAY_CA")?;
        let tcp = tokio::net::TcpStream::connect((host, port)).await?;
        tcp.set_nodelay(true)?;
        let mut io = tls_stream(tcp, host, ca.as_deref()).await?;
        channel.write(&mut io).await?;
        Ok(io)
    })
    .await
    .context("Gateway connection timed out")?
}
pub(crate) async fn tls_stream(
    io: impl Stream + 'static,
    server: &str,
    ca: Option<&[u8]>,
) -> Result<Io> {
    let mut roots = RootCertStore::empty();
    if let Some(bytes) = ca {
        for cert in CertificateDer::pem_slice_iter(bytes) {
            roots.add(cert?)?;
        }
    } else {
        roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    }
    ensure!(!roots.is_empty(), "Missing endpoint CA");
    let host = ServerName::try_from(server.to_owned()).context("Invalid serverName")?;
    #[allow(deprecated)]
    let provider = tokio_rustls::rustls::crypto::ring::default_provider();
    let config = ClientConfig::builder_with_provider(provider.into())
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Box::new(
        TlsConnector::from(std::sync::Arc::new(config))
            .connect(host, io)
            .await
            .context("Endpoint TLS failed")?,
    ))
}

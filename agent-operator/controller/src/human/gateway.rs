//! Token-directed routing. Only the selected agent service receives the bearer.
use super::*;
use crate::{
    reconcile::now,
    resources::{key, Agent, AgentRun, GroveGroup, GroveRoleBinding},
    services::Target,
};
use k8s_openapi::api::core::v1::Service;
use kube::{Api, ResourceExt};
use tokio::{net::TcpStream, time::timeout};
use tokio_rustls::{
    client::TlsStream,
    rustls::{pki_types::ServerName, ClientConfig},
    TlsConnector,
};
type Peer = TlsStream<TcpStream>;
fn owner(s: &Service) -> Result<String> {
    let o = s
        .metadata
        .owner_references
        .as_deref()
        .unwrap_or_default()
        .iter()
        .find(|o| o.controller == Some(true))
        .context("missing owner")?;
    ensure!(
        s.metadata.deletion_timestamp.is_none()
            && o.kind == "AgentRun"
            && !o.uid.is_empty()
            && s.labels().get("workloads.grove/run") == Some(&o.uid),
        "wrong owner"
    );
    Ok(o.uid.clone())
}
#[derive(PartialEq)]
struct Plan {
    run: String,
    name: String,
    host: String,
    port: u16,
    ip: std::net::IpAddr,
    ca: String,
    preamble: bool,
}
async fn handshake(plan: &Plan, tcp: TcpStream, token: &str) -> Result<Peer> {
    let mut io = server_connection(&plan.host, &plan.ca, tcp).await?;
    if plan.preamble {
        crate::transport::open(&mut io, token, false).await?;
    }
    Ok(io)
}

async fn server_connection(host: &str, ca: &str, tcp: TcpStream) -> Result<Peer> {
    let mut roots = RootCertStore::empty();
    for cert in CertificateDer::pem_slice_iter(ca.as_bytes()) {
        roots.add(cert?)?;
    }
    #[allow(deprecated)]
    let tls = ClientConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let io = TlsConnector::from(Arc::new(tls))
        .connect(ServerName::try_from(host.to_owned())?, tcp)
        .await?;
    Ok(io)
}
mod disconnect;
mod public;
mod readiness;
mod standalone;
pub(crate) use standalone::serve;

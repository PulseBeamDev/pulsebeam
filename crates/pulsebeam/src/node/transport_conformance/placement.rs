use std::net::SocketAddr;

use anyhow::Result;
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};

use pulsebeam_runtime::{
    net::tcp::{TcpListener, TcpStream},
    sync::CancellationToken,
};
use tokio_rustls::TlsAcceptor;

pub(super) struct Tls {
    pub(super) https: TlsAcceptor,
    pub(super) certificate: CertificateDer<'static>,
}

#[allow(
    clippy::disallowed_types,
    reason = "rustls requires shared immutable HTTPS configuration"
)]
pub(super) fn tls() -> Result<Tls> {
    use std::sync::Arc;

    let identity =
        rcgen::generate_simple_self_signed(vec!["localhost".into(), "127.0.0.1".into()])?;
    let certificate = identity.cert.der().clone();
    let key = PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der());
    let https = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])?
    .with_no_client_auth()
    .with_single_cert(vec![certificate.clone()], key.into())?;
    Ok(Tls {
        https: TlsAcceptor::from(Arc::new(https)),
        certificate,
    })
}

/// Mirror TLS termination in front of the node's real placement HTTP API.
pub(super) async fn placement_https(
    listener: TcpListener,
    acceptor: TlsAcceptor,
    backend: SocketAddr,
    shutdown: CancellationToken,
) -> Result<()> {
    loop {
        let (socket, _) = pulsebeam_runtime::select! {
            connection = listener.accept() => connection?,
            () = shutdown.cancelled() => return Ok(()),
        };
        let acceptor = acceptor.clone();
        let shutdown = shutdown.clone();
        drop(pulsebeam_runtime::task::spawn_local(async move {
            let copy = async {
                let mut incoming = acceptor.accept(socket).await?;
                let mut outgoing = TcpStream::connect(backend).await?;
                pulsebeam_runtime::io::copy_bidirectional(&mut incoming, &mut outgoing).await
            };
            pulsebeam_runtime::select! {
                result = copy => {
                    if let Err(error) = result {
                        tracing::debug!(%error, "conformance HTTPS placement connection ended");
                    }
                }
                () = shutdown.cancelled() => {}
            }
        }));
    }
}

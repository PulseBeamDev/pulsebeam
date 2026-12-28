use super::{destination::DestinationServer, support::TestResult};
use tokio::net::TcpListener;
pub struct NativeEndpoint {
    pub https: String,
    pub certificate: Vec<u8>,
}

impl DestinationServer {
    pub async fn with_native() -> TestResult<(Self, NativeEndpoint)> {
        let tls = native_fixture::placement::tls()?;
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let endpoint = NativeEndpoint {
            https: format!("https://{}", listener.local_addr()?),
            certificate: tls.certificate.to_vec(),
        };
        let server = Self::bind_configured("127.0.0.1:0".parse()?, move |node, address| {
            let listener = TcpListener::from_std(listener)?;
            tokio::task::spawn_local(native_fixture::placement::placement_https(
                listener,
                tls.https,
                address,
                pulsebeam_runtime::sync::CancellationToken::new(),
            ));
            Ok(node)
        })
        .await?;
        Ok((server, endpoint))
    }
}

use super::{destination::DestinationServer, support::TestResult};
use tokio::net::TcpListener;
pub struct LiteEndpoint {
    pub https: String,
    pub certificate: Vec<u8>,
}

impl DestinationServer {
    pub async fn with_lite(
        configure: impl FnOnce(pulsebeam::node::NodeBuilder) -> TestResult<pulsebeam::node::NodeBuilder>
        + Send
        + 'static,
    ) -> TestResult<(Self, LiteEndpoint)> {
        let tls = lite_fixture::placement::tls()?;
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let endpoint = LiteEndpoint {
            https: format!("https://{}", listener.local_addr()?),
            certificate: tls.certificate.to_vec(),
        };
        let server = Self::bind_configured("127.0.0.1:0".parse()?, move |node, address| {
            let listener = TcpListener::from_std(listener)?;
            tokio::task::spawn_local(lite_fixture::placement::placement_https(
                listener,
                tls.https,
                address,
                tokio_util::sync::CancellationToken::new(),
            ));
            configure(node)
        })
        .await?;
        Ok((server, endpoint))
    }
}

//! A provisioned adjacency owns one attempt at a time. Cancellation drops
//! the active session (including its routing lease) or the pending retry.
use super::{Duration, Instant, Neighbor, Result, Role, Session, SocketAddr};
use anyhow::Context;
use pulsebeam_runtime::{
    net::tcp::{self, TcpListener},
    rand::{RngCore, os_rng},
    time::sleep,
};
use rustls::pki_types::CertificateDer;
use std::io::{self, ErrorKind};
use std::time::SystemTime;

// WebPKI validates the chain at handshake. Its verdict does not schedule
// retirement of a live TLS stream or the SRTP keys exported from it.
pub(super) fn not_after(chain: &[CertificateDer<'_>]) -> Result<SystemTime> {
    let mut earliest = None;
    for der in chain {
        let (rest, cert) = x509_parser::parse_x509_certificate(der)
            .map_err(|_| anyhow::anyhow!("invalid Fabric certificate"))?;
        anyhow::ensure!(rest.is_empty(), "trailing Fabric certificate data");
        let seconds = u64::try_from(cert.validity().not_after.timestamp())?;
        earliest = Some(seconds.min(earliest.unwrap_or(seconds)));
    }
    SystemTime::UNIX_EPOCH
        .checked_add(Duration::from_secs(earliest.context("empty Fabric chain")?))
        .context("Fabric certificate expiry overflow")
}

pub(super) fn expiry(not_after: SystemTime) -> Result<Instant> {
    let now = Instant::now();
    let remaining = not_after
        .duration_since(SystemTime::now())
        .ok()
        .filter(|d| !d.is_zero())
        .context("Fabric credential expired")?;
    now.checked_add(remaining)
        .context("Fabric credential deadline overflow")
}

pub(super) fn timeout(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::TimedOut, message)
}
pub(super) fn before(deadline: Instant, message: &'static str) -> Result<()> {
    if Instant::now() >= deadline {
        return Err(timeout(message).into());
    }
    Ok(())
}

#[derive(Debug)]
pub(in crate::cluster::fabric) struct Renew;
impl std::fmt::Display for Renew {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Fabric association requires fresh keys")
    }
}
impl std::error::Error for Renew {}

// Protocol, identity, local capacity and policy errors are terminal. In
// particular, never classify an application error by its display text.
fn transient(error: &anyhow::Error) -> bool {
    error.is::<Renew>()
        || error.downcast_ref::<io::Error>().is_some_and(|e| {
            matches!(
                e.kind(),
                ErrorKind::ConnectionRefused
                    | ErrorKind::ConnectionReset
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::NetworkDown
                    | ErrorKind::HostUnreachable
                    | ErrorKind::NetworkUnreachable
                    | ErrorKind::BrokenPipe
                    | ErrorKind::UnexpectedEof
                    | ErrorKind::TimedOut
                    | ErrorKind::Interrupted
            )
        })
}

#[derive(Default)]
struct Backoff {
    upper_ms: u64,
}
impl Backoff {
    fn next(&mut self, random: u64) -> Duration {
        self.upper_ms = self.upper_ms.saturating_mul(2).clamp(100, 5000);
        let floor = self.upper_ms / 2;
        Duration::from_millis(
            floor.saturating_add(random.checked_rem(floor.saturating_add(1)).unwrap_or(0)),
        )
    }
}

impl Neighbor {
    /// Only the dialer initiates retries. A clean return from the service
    /// means intentional shutdown, not a failed connection.
    pub(in crate::cluster::fabric) async fn maintain(
        &self,
        local: SocketAddr,
        mut serve: impl AsyncFnMut(Session) -> Result<()>,
    ) -> Result<()> {
        if matches!(self.role, Role::Listen(_)) {
            return self.listen(tcp::bind(local).await?, serve).await;
        }
        let mut rng = os_rng();
        let mut backoff = Backoff::default();
        loop {
            let error = match self.dial(local.ip()).await {
                Ok(session) => {
                    let start = session.activated;
                    let Err(error) = serve(session).await else {
                        return Ok(());
                    };
                    if start.elapsed() >= self.policy.silence {
                        backoff = Backoff::default();
                    }
                    error
                }
                Err(error) => error,
            };
            if !transient(&error) {
                return Err(error);
            }
            sleep(backoff.next(rng.next_u64())).await;
        }
    }

    pub(super) async fn listen(
        &self,
        listener: TcpListener,
        mut serve: impl AsyncFnMut(Session) -> Result<()>,
    ) -> Result<()> {
        loop {
            let (tcp, _) = listener.accept().await?;
            let accepted = Instant::now();
            // An unauthenticated attempt cannot disable the listener. Drain
            // duplicates even during setup so they cannot wait in the accept
            // backlog and become the next generation after a disconnect.
            let attempt = async {
                let Ok(session) = self.accept(tcp, accepted).await else {
                    return Ok(false);
                };
                match serve(session).await {
                    Ok(()) => Ok(true),
                    Err(e) if transient(&e) => Ok(false),
                    Err(e) => Err(e),
                }
            };
            pulsebeam_runtime::pin!(attempt);
            loop {
                pulsebeam_runtime::select! {
                    biased;
                    result=&mut attempt=>{
                        if result? {return Ok(())}
                        break;
                    }
                    duplicate=listener.accept()=>{drop(duplicate?);}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn jitter_grows_then_stays_bounded_and_only_transport_failures_retry() {
        let mut low = Backoff::default();
        let mut high = Backoff::default();
        for max in [100, 200, 400, 800, 1600, 3200, 5000, 5000] {
            assert_eq!(low.next(0), Duration::from_millis(max / 2));
            assert_eq!(high.next(max / 2), Duration::from_millis(max));
        }
        assert!(transient(&timeout("control silence").into()));
        assert!(transient(
            &io::Error::from(ErrorKind::ConnectionReset).into()
        ));
        assert!(!transient(&io::Error::from(ErrorKind::InvalidData).into()));
        assert!(!transient(&anyhow::anyhow!("control silence")));
    }
}

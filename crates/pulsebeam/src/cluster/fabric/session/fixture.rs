//! The same roster, leaf issuance and file-based credentials on loopback and simulated hosts.
use super::{Context, Identity, NonZeroU16, NonZeroU64, Result, RootCertStore, SocketAddr};
use crate::cluster::fabric::provision::{
    Credentials, End, Id, Link, Manifest, Router as Provisioned,
};
use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair};
use rustls::pki_types::PrivatePkcs8KeyDer;
use std::num::{NonZeroU32, NonZeroUsize};

pub(super) fn identities(
    wrong_client: bool,
    wrong_server: bool,
) -> Result<(Identity, Identity, String)> {
    issue_identities(wrong_client, wrong_server, None)
}

pub(super) fn issue_identities(
    wrong_client: bool,
    wrong_server: bool,
    client_expiry: Option<std::time::SystemTime>,
) -> Result<(Identity, Identity, String)> {
    let mut ca = CertificateParams::default();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let key = KeyPair::generate()?;
    let mut roots = RootCertStore::empty();
    let root = ca.self_signed(&key)?;
    roots.add(root.der().clone())?;
    let issuer = Issuer::from_params(&ca, key);
    let issue = |usage| -> Result<_> {
        let key = KeyPair::generate()?;
        let mut params = CertificateParams::new(vec!["neighbor.test".into()])?;
        if matches!(usage, ExtendedKeyUsagePurpose::ClientAuth)
            && let Some(expiry) = client_expiry
        {
            params.not_after = expiry.into();
        }
        params.extended_key_usages.push(usage);
        let cert = params.signed_by(&key, &issuer)?;
        Ok((
            cert.der().clone(),
            PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        ))
    };
    let (a, ak) = issue(ExtendedKeyUsagePurpose::ClientAuth)?;
    let (b, bk) = issue(ExtendedKeyUsagePurpose::ServerAuth)?;
    let dial = Identity {
        chain: vec![a.clone()],
        key: ak,
        roots: roots.clone(),
        peer_leaf: if wrong_server {
            issue(ExtendedKeyUsagePurpose::ServerAuth)?.0
        } else {
            b.clone()
        },
    };
    let listen = Identity {
        chain: vec![b],
        key: bk,
        roots,
        peer_leaf: if wrong_client {
            issue(ExtendedKeyUsagePurpose::ClientAuth)?.0
        } else {
            a
        },
    };
    Ok((dial, listen, root.pem()))
}

pub(super) fn link(
    [low, high]: [Id; 2],
    [a, b]: [SocketAddr; 2],
    [left, right]: [u16; 2],
) -> Result<Link> {
    let rate = NonZeroU64::new(100_000_000).context("nonzero fixture value")?;
    let end = |router, tcp, udp: u16| -> Result<End> {
        Ok(End {
            router,
            tcp,
            udp_port: NonZeroU16::new(udp).context("nonzero fixture value")?,
            cost: 1,
            qualified_payload: 1232,
            egress: NonZeroU64::new(u64::from(udp)).context("egress")?,
            qualified_bps: rate,
        })
    };
    Ok(Link {
        ends: [end(low, a, left)?, end(high, b, right)?],
        session_bps: rate,
        feedback_ms: NonZeroU32::new(40).context("nonzero fixture value")?,
        feedback_age_ms: NonZeroU32::new(1000).context("nonzero fixture value")?,
        setup_ms: NonZeroU32::new(3000).context("nonzero fixture value")?,
        idle_ms: NonZeroU32::new(1000).context("nonzero fixture value")?,
        silence_ms: NonZeroU32::new(5000).context("nonzero fixture value")?,
        active_ssrcs: NonZeroUsize::new(2).context("nonzero fixture value")?,
        epoch_ssrcs: NonZeroUsize::new(4).context("nonzero fixture value")?,
    })
}

pub(super) fn manifest(
    link: Link,
    dirs: [&std::path::Path; 2],
    members: [pulsebeam_core::identity::NodeId; 2],
    restart: bool,
) -> Result<(Manifest, [Credentials; 2])> {
    let [low, high] = link.ends.map(|e| e.router);
    let (dial, listen, root) = identities(false, false)?;
    let rate = link.session_bps;
    let entry = |id, member, identity: &Identity| -> Result<Provisioned> {
        Ok(Provisioned {
            id,
            member,
            edge: true,
            region: NonZeroU64::MIN,
            name: "neighbor.test".into(),
            certificate_der: identity.chain.first().context("missing leaf")?.clone(),
        })
    };

    let manifest = Manifest {
        ceiling: 1232,
        namespaces: vec!["a".into()],
        routers: vec![
            entry(low, members[0], &dial)?,
            entry(high, members[1], &listen)?,
        ],
        links: vec![link],
        gateways: vec![],
        normal_bps: rate,
        failover_bps: rate,
        interests: NonZeroUsize::new(3).context("nonzero fixture value")?,
        declarations: NonZeroUsize::MIN,
        repair: true,
    };

    let paths = |dir: &std::path::Path, router| Credentials {
        router,
        certificate_pem: dir.join("chain.pem"),
        private_key_pem: dir.join("key.pem"),
        peer_ca_pem: dir.join("roots.pem"),
    };

    if restart {
        let plan = manifest.clone().validate()?;
        assert!(plan.prepare(members[0], &[paths(dirs[0], low)]).is_err());
        assert!(plan.prepare(members[1], &[paths(dirs[1], high)]).is_err());
    }
    let files = |dir: &std::path::Path, router, identity: &Identity| -> Result<Credentials> {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        let files = paths(dir, router);
        let pem = |label: &str, bytes: &[u8]| {
            format!(
                "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
                STANDARD.encode(bytes)
            )
        };
        std::fs::write(
            &files.certificate_pem,
            pem(
                "CERTIFICATE",
                identity.chain.first().context("missing leaf")?.as_ref(),
            ),
        )?;
        std::fs::write(
            &files.private_key_pem,
            pem("PRIVATE KEY", identity.key.secret_der()),
        )?;
        std::fs::write(&files.peer_ca_pem, &root)?;
        Ok(files)
    };
    let left_files = files(dirs[0], low, &dial)?;
    let right_files = files(dirs[1], high, &listen)?;

    Ok((manifest, [left_files, right_files]))
}

#[cfg(all(test, not(feature = "sim")))]
use pulsebeam_runtime::net::tcp::{self, TcpListener};

#[cfg(all(test, not(feature = "sim")))]
pub(super) async fn reserve_link(
    low: Id,
    high: Id,
) -> Result<(Link, [TcpListener; 2], [std::net::UdpSocket; 2])> {
    use std::net::UdpSocket;
    let listener = tcp::bind("[::1]:0".parse()?).await?;
    let left = UdpSocket::bind("[::1]:0")?;
    let right = UdpSocket::bind("[::1]:0")?;

    let local = tcp::bind("[::1]:0".parse()?).await?;
    let link = link(
        [low, high],
        [local.local_addr()?, listener.local_addr()?],
        [left.local_addr()?.port(), right.local_addr()?.port()],
    )?;
    Ok((link, [local, listener], [left, right]))
}

#[cfg(all(test, not(any(feature = "sim", feature = "cluster-tests"))))]
pub(crate) async fn loopback_pair(
    dirs: [&std::path::Path; 2],
    namespace: String,
    interests: NonZeroUsize,
    gateway_origin: bool,
) -> Result<[crate::cluster::fabric::provision::Host; 2]> {
    let (path, _listeners, _sockets) = reserve_link(
        Id(NonZeroU64::MIN),
        Id(NonZeroU64::new(2).context("second router")?),
    )
    .await?;
    let [(mut a, first), (mut b, second)] = configured_pair(dirs, path)?;
    a.roster.namespaces = vec![namespace];
    if gateway_origin {
        let name = "application.test".to_owned();
        let cert = rcgen::generate_simple_self_signed(vec![name.clone()])?;
        let edge = Id(NonZeroU64::MAX);
        let backbone = a.roster.routers.first_mut().context("missing origin")?;
        backbone.edge = false;
        a.roster.gateways.push([backbone.id, edge]);
        a.roster.routers.push(Provisioned {
            id: edge,
            member: first.node_id(),
            edge: true,
            region: edge.0,
            name,
            certificate_der: cert.cert.der().clone(),
        });
    }
    a.roster.interests = interests;
    b.roster = a.roster.clone();
    Ok([a.start(first).await?, b.start(second).await?])
}

#[cfg(feature = "sim")]
pub fn simulated_pair(
    dirs: [&std::path::Path; 2],
    ips: [std::net::IpAddr; 2],
) -> Result<
    [(
        crate::cluster::fabric::provision::MemberConfig,
        crate::cluster::MemberBoot,
    ); 2],
> {
    let ids = [
        Id(NonZeroU64::MIN),
        Id(NonZeroU64::new(2).context("second router")?),
    ];
    configured_pair(
        dirs,
        link(ids, ips.map(|ip| SocketAddr::new(ip, 7443)), [7444, 7444])?,
    )
}

#[cfg(any(feature = "sim", not(feature = "cluster-tests")))]
fn configured_pair(
    dirs: [&std::path::Path; 2],
    path: Link,
) -> Result<
    [(
        crate::cluster::fabric::provision::MemberConfig,
        crate::cluster::MemberBoot,
    ); 2],
> {
    use crate::cluster::{MemberBoot, fabric::provision::MemberConfig, identity::Identity as Boot};
    let [a, b] = dirs;
    let boots = [
        MemberBoot(Boot::allocate(a)?),
        MemberBoot(Boot::allocate(b)?),
    ];
    let (mut roster, peers) =
        manifest(path, dirs, boots.each_ref().map(MemberBoot::node_id), false)?;
    roster.declarations = NonZeroUsize::new(2).context("duplex publications")?;
    let [left, right] = peers.map(|c| MemberConfig {
        roster: roster.clone(),
        credentials: vec![c],
    });
    let [a, b] = boots;
    Ok([(left, a), (right, b)])
}

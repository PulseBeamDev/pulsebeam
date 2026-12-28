#![cfg(all(target_os = "linux", not(feature = "sim")))]

use std::{net::SocketAddr, num::NonZeroUsize, path::Path};

use pulsebeam_core::auth::ApiSigningKey;
use pulsebeam_runtime::sync::CancellationToken;
use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair};

use super::*;
use crate::cluster::{self, mesh};

const REGION: &str = "regional-lanes";
const EPOCH: [u8; 16] = [9; 16];
const HOSTNAMES: [&str; 2] = ["regional-edge.test", "regional-router.test"];
pub(crate) async fn ownership_members(
    dirs: [&Path; 2],
    namespace: String,
    enrolled: bool,
    ports: [cluster::OwnershipTls; 2],
) -> anyhow::Result<[cluster::ActiveDeployment; 2]> {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use cluster::{MembershipOptions, fabric::session::fixture::loopback_config};
    let gossip_a = std::net::UdpSocket::bind("[::1]:0")?;
    let gossip_b = std::net::UdpSocket::bind("[::1]:0")?;
    let [(a, first), (b, second)] =
        loopback_config(dirs, namespace, NonZeroUsize::new(8).unwrap(), false).await?;
    // Provision the next startup, never inject the fixture's live boot.
    let slots = [first, second].map(|boot| {
        (
            boot.node_id(),
            NonZeroU64::new(boot.generation())
                .unwrap()
                .checked_add(1)
                .unwrap(),
        )
    });
    let keys = [11, 12].map(|n| ApiSigningKey::from_seed([n; 32]));
    let start = async |i: usize,
                       config: cluster::fabric::provision::MemberConfig,
                       reserved: std::net::UdpSocket| {
        let receipt_key_file = dirs[i].join("issuer.key");
        std::fs::write(&receipt_key_file, keys[i].to_secret_string())?;
        let input = &config.credentials[0];
        let tls = &ports[i];
        let mut document = format!(
            r#"
boot_admission = {enrolled}
[ownership]
local_node = "{}"
local_generation = {}
authority_epoch = "09090909090909090909090909090909"
receipt_key_file = {receipt_key_file:?}
[[ownership.peers]]
node = "{}"
generation = {}
receipt_key = "{}"
[ownership.peers.tls]
listen = "{}"
endpoint = "{}"
peer_name = {:?}
certificate_pem = {:?}
private_key_pem = {:?}
peer_ca_pem = {:?}
peer_certificate_der = {:?}
[[fabric.credentials]]
router = "{}"
certificate_pem = {:?}
private_key_pem = {:?}
peer_ca_pem = {:?}
[fabric.roster]
ceiling = 1232
namespaces = {:?}
normal_bps = 100000000
failover_bps = 100000000
interests = 8
declarations = 2
repair = true
gateways = []
"#,
            slots[i].0,
            slots[i].1,
            slots[1 - i].0,
            slots[1 - i].1,
            keys[1 - i].public_key(),
            tls.listen,
            tls.endpoint,
            tls.peer_name,
            tls.certificate_pem,
            tls.private_key_pem,
            tls.peer_ca_pem,
            tls.peer_certificate_der,
            input.router.0,
            input.certificate_pem,
            input.private_key_pem,
            input.peer_ca_pem,
            config.roster.namespaces
        );
        for r in &config.roster.routers {
            document.push_str(&format!(
                r#"
[[fabric.roster.routers]]
id = "{}"
member = "{}"
edge = true
region = 1
name = {:?}
certificate_der = "{}"
"#,
                r.id.0,
                r.member,
                r.name,
                URL_SAFE_NO_PAD.encode(&r.certificate_der)
            ));
        }
        document.push_str(
            r#"
[[fabric.roster.links]]
session_bps = 100000000
feedback_ms = 40
feedback_age_ms = 1000
setup_ms = 3000
active_ssrcs = 2
epoch_ssrcs = 4
"#,
        );
        for end in config.roster.links[0].ends {
            document.push_str(&format!(
                r#"
[[fabric.roster.links.ends]]
router = "{}"
tcp = "{}"
udp_port = {}
qualified_payload = 1232
egress = 1
qualified_bps = 100000000
"#,
                end.router.0, end.tcp, end.udp_port
            ));
        }
        let config: cluster::Deployment = toml::from_str(&document)?;
        let mut ambiguous = config.clone();
        ambiguous.transit_member = Some(slots[i].0);
        assert!(ambiguous.prepare().await.is_err());
        let mut broken = config.clone();
        broken.ownership.as_mut().unwrap().peers[0]
            .tls
            .private_key_pem = ports[1 - i].private_key_pem.clone();
        assert!(broken.prepare().await.is_err());
        let listen = reserved.local_addr()?;
        let options = MembershipOptions {
            cluster_id: REGION.into(),
            listen,
            advertise: listen,
            seeds: vec![],
            data_dir: dirs[i].to_owned(),
        };
        let prepared = config.clone().prepare().await?;
        if enrolled {
            prepared.enroll(options.data_dir.clone()).await?;
        } else {
            assert!(prepared.enroll(options.data_dir.clone()).await.is_err());
            let end = config.fabric.roster.links[0].ends[i];
            let udp = SocketAddr::new(end.tcp.ip(), end.udp_port.get());
            for (listen, advertise, expected) in [
                (udp, udp, "membership and Fabric UDP listeners overlap"),
                (
                    listen,
                    "[::]:1".parse()?,
                    "invalid gossip advertised address",
                ),
                (listen, listen, "binding gossip UDP"),
            ] {
                let bad = MembershipOptions {
                    listen,
                    advertise,
                    ..options.clone()
                };
                let result = config.clone().prepare().await?.start(bad).await;
                assert_eq!(result.err().unwrap().to_string(), expected);
            }
        }
        drop(reserved);
        if enrolled && i == 0 {
            // A later incarnation must work with the original enrollment.
            let first = config.prepare().await?.start(options.clone()).await?;
            assert_eq!(first.host.boot().generation(), slots[i].1.get());
            first.membership.finish().await?;
            drop(first.host);
        }
        let active = prepared.start(options).await?;
        assert_eq!(
            active.host.boot().generation(),
            slots[i].1.get() + u64::from(enrolled && i == 0)
        );
        anyhow::Ok(active)
    };
    Ok([start(0, a, gossip_a).await?, start(1, b, gossip_b).await?])
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn admitted_ownership_boot_fences_the_old_lane_even_if_the_new_lane_closed() {
    use cluster::admission::BootSession;
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let paths = dirs.each_ref().map(tempfile::TempDir::path);
    issue_control_identities(paths[0], paths);
    let [
        cluster::ActiveDeployment {
            membership: mut service,
            host: local,
            mut peers,
        },
        cluster::ActiveDeployment {
            membership: other,
            host: remote,
            ..
        },
    ] = ownership_members(
        paths,
        "test".into(),
        true,
        control_ports(
            paths[0],
            paths,
            ["[::1]:9001".parse().unwrap(), "[::1]:9002".parse().unwrap()],
        ),
    )
    .await
    .unwrap();
    let node = remote.boot().node_id();
    let first = NonZeroU64::new(remote.boot().generation()).unwrap();
    let next = first.checked_add(1).unwrap();
    let boot = service.boot.take().unwrap();
    let (peer, _) = peers.pop().unwrap();
    let mut roster = [(peer, ())];
    let minimum = roster[0].0.local.1;
    roster[0].0.authority_epoch = [3; 16];
    assert!(boot.bind_ownership(&mut roster).is_err());
    assert_eq!(roster[0].0.local.1, minimum);
    roster[0].0.authority_epoch = EPOCH;
    roster[0].0.local.1 = boot.member.generation.checked_add(1).unwrap();
    assert!(boot.bind_ownership(&mut roster).is_err());
    roster[0].0.local.1 = minimum;
    boot.bind_ownership(&mut roster).unwrap();
    let [(peer, ())] = roster;
    assert_eq!(peer.local.1, boot.member.generation);
    assert!(peer.local.1 > minimum);
    let (tx, candidates) = mpsc::channel(4);
    let (proofs, mut admissions) = mpsc::channel(4);
    let offer = |generation, pin| {
        let (control, stream) =
            pulsebeam_link::StreamControl::new_authenticated(NonZeroUsize::new(32 * 1024).unwrap());
        assert!(
            tx.try_send(BootSession {
                peer: mesh::Member { node, generation },
                boot_id: [pin; 32],
                session: [pin; 32],
                control
            })
            .is_ok()
        );
        stream
    };
    let _old = offer(first, 1);
    drop(offer(next, 2));
    let _stale = offer(first, 1);
    let _current = offer(next, 2);
    drop(tx);
    boot.admit_sessions(candidates, proofs, CancellationToken::new())
        .await
        .unwrap();

    let mut actor = actor(Some(local.registrar().unwrap()));
    actor.add_ownership_peer(peer, None).unwrap();
    let sibling = actor.open_ownership_peer(NodeId::new(), first).unwrap();
    let now = Instant::now();
    actor
        .admit_ownership_boot(admissions.try_recv().unwrap(), now)
        .unwrap();
    actor.drive_provisioned_peers(now);
    actor.drive_provisioned_peers(now + transfer::RETRY);
    let old = actor.peer_ownership.active_session(node, first).unwrap();
    assert_eq!(actor.peer_ownership.session_origin(old), Ok((node, first)));

    let later = now + REOPEN;
    actor
        .admit_ownership_boot(admissions.try_recv().unwrap(), later)
        .unwrap();
    assert!(actor.peer_ownership.session_origin(old).is_err());
    assert!(actor.peer_ownership.active_session(node, next).is_none());
    let Some(Authority::Provisioned(trust)) = &actor.receipt_trust else {
        panic!("missing trust")
    };
    use crate::control::controller::ownership::receipt::{Issuer as PeerIssuer, PeerTrust as _};
    let issuer = PeerIssuer {
        node,
        incarnation: next,
        ..trust.issuer()
    };
    assert!(trust.eligible_key(issuer).is_some());
    assert!(
        trust
            .eligible_key(PeerIssuer {
                incarnation: first,
                ..issuer
            })
            .is_none()
    );
    actor
        .admit_ownership_boot(admissions.try_recv().unwrap(), later)
        .unwrap();
    assert!(admissions.try_recv().is_err());
    actor.drive_provisioned_peers(later);
    actor.drive_provisioned_peers(later + transfer::RETRY);
    assert!(actor.peer_ownership.active_session(node, next).is_some());
    assert!(actor.peer_ownership.session_origin(sibling).is_ok());
    service.finish().await.unwrap();
    other.finish().await.unwrap();
}

pub(crate) fn control_ports(
    root: &Path,
    dirs: [&Path; 2],
    control_addr: [SocketAddr; 2],
) -> [cluster::OwnershipTls; 2] {
    [0, 1].map(|i| {
        let other = 1 - i;
        let dir = dirs[i];
        cluster::OwnershipTls {
            listen: control_addr[i],
            endpoint: control_addr[other],
            peer_name: HOSTNAMES[other].into(),
            certificate_pem: dir.join("control.pem"),
            private_key_pem: dir.join("control-key.pem"),
            peer_ca_pem: root.join("ca.pem"),
            peer_certificate_der: dirs[other].join("control.der"),
        }
    })
}

pub(crate) fn issue_control_identities(root: &Path, dirs: [&Path; 2]) {
    let mut ca = CertificateParams::default();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let key = KeyPair::generate().unwrap();
    std::fs::write(root.join("ca.pem"), ca.self_signed(&key).unwrap().pem()).unwrap();
    let issuer = Issuer::from_params(&ca, key);
    for (dir, hostname) in dirs.into_iter().zip(HOSTNAMES) {
        std::fs::create_dir_all(dir).unwrap();
        let mut params = CertificateParams::new(vec![hostname.into()]).unwrap();
        params.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ];
        let key = KeyPair::generate().unwrap();
        let certificate = params.signed_by(&key, &issuer).unwrap();
        std::fs::write(dir.join("control.pem"), certificate.pem()).unwrap();
        std::fs::write(dir.join("control.der"), certificate.der()).unwrap();
        std::fs::write(dir.join("control-key.pem"), key.serialize_pem()).unwrap();
    }
}

pub(crate) fn actor(publishers: Option<cluster::fabric::provision::Registrar>) -> ControllerActor {
    let (command_tx, _commands) = pulsebeam_queue::bounded(NonZeroUsize::MIN);
    ControllerActor::new(
        pulsebeam_runtime::rand::seeded_rng(50),
        vec![command_tx],
        vec![],
        publishers,
    )
}

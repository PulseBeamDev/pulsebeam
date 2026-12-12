pub mod client;
pub mod decoder;
pub mod harness;
mod install_witness;
pub mod media;
pub(in crate::tests) mod media_claims;
pub mod native;
pub mod native_audio;
pub mod native_origin;
pub mod native_video;
pub mod oracle;
pub mod provenance;

pub(super) use install_witness::publish_install_witness;

pub use harness::{
    Capacity, Content, Experience, LinkProfile, LinkReport, LocalNodeSim, MAX_TIME_TO_FIRST_FRAME,
    Participant, Playback, PlaybackExpectation, Property, Reorder, Room, Step, UdpDelay,
    VideoQuality,
};

use pulsebeam_core::auth::{
    DEVELOPMENT_API_KEY_ID, DEVELOPMENT_API_PUBLIC_KEY, DEVELOPMENT_PROJECT_ID, KeyRegistry,
    KeyRegistryEntry,
};
use pulsebeam_runtime::net::UdpMode;
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant},
};

/// The seed every plan runs under unless it pins its own.
///
/// Fixed, so an ordinary run reproduces exactly and a failure bisects.
pub const DEFAULT_SIM_SEED: u64 = 0xDEAD_BEEF;
pub const DEFAULT_SIM_SHARDS: usize = 4;
pub const DEFAULT_SIM_UDP_MODE: UdpMode = UdpMode::Batch;

/// The seed for this process, `DEFAULT_SIM_SEED` unless `PULSEBEAM_SIM_SEED`
/// overrides it.
///
/// One fixed seed samples one point out of the space of orderings, latencies
/// and losses these plans can produce, and then reports that point forever. The
/// override is what lets the same suite sweep the rest of the space without
/// giving up reproducibility: a sweep failure names its seed, and
/// `./bazel run //:replay -- --seed <n>` replays exactly that run.
///
/// A malformed value is refused rather than silently ignored — a sweep that
/// quietly ran 200 iterations of the default seed would report the opposite of
/// what it found.
pub fn sim_seed() -> u64 {
    match std::env::var("PULSEBEAM_SIM_SEED") {
        Err(_) => DEFAULT_SIM_SEED,
        Ok(raw) => raw
            .trim()
            .parse()
            .unwrap_or_else(|_| panic!("PULSEBEAM_SIM_SEED={raw:?} is not a u64")),
    }
}

static NEXT_SUBNET: AtomicU32 = AtomicU32::new(0);

/// Subnets available to plans. Excludes 0 and 255, and the address space is a byte.
const SUBNET_CAPACITY: u32 = 200;

/// Hand out a subnet no other plan in this process is using.
///
/// The subnet is what isolates a plan: link capacity, loss, reordering and duplication all live in
/// process-global registries keyed by address, and cargo runs these plans in parallel. Two plans on
/// one subnet therefore share a network - each silently reconfiguring the other's link, producing a
/// failure that depends on which plans happen to overlap and reproduces only under load.
///
/// Wrapping is refused rather than silently reused. Exhaustion is a real limit that a growing
/// suite will reach, and the failure it causes is the hardest possible kind to diagnose, so it must
/// announce itself.
pub fn reserve_subnet() -> u8 {
    let next = NEXT_SUBNET.fetch_add(1, Ordering::Relaxed);
    assert!(
        next < SUBNET_CAPACITY,
        "simulator subnets exhausted after {SUBNET_CAPACITY} plans in one process: plans would \
         start sharing a network and silently reconfiguring each other's link. Give the address \
         space another octet rather than letting the counter wrap."
    );
    // Avoid 0 and 255.
    u8::try_from(1 + next).expect("the assertion above bounds this below 255")
}

pub fn subnet_ip(subnet: u8, host: u8) -> IpAddr {
    format!("192.168.{subnet}.{host}").parse().unwrap()
}

pub fn subnet_ip_v6(subnet: u8, host: u8) -> IpAddr {
    IpAddr::V6(Ipv6Addr::new(
        0xfe80,
        0,
        0,
        0,
        0,
        0,
        u16::from(subnet),
        u16::from(host),
    ))
}

pub fn unspecified_addr(ip: IpAddr, port: u16) -> SocketAddr {
    match ip {
        IpAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port),
        IpAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port),
    }
}

const RTC_PORT: u16 = 3478;

/// Configure an SFU node for the simulation.
///
/// `shards` above one also sets `room_partition_size(1)` and `round_robin_rooms()`.
/// Both halves matter: extra shards make `hash(peer_addr)` and `hash(room_id)`
/// disagree, which is the cross-shard TCP egress case, but only the local partition index puts a
/// room's *participants* on different shards. Without it a room of fewer than
/// sixteen is co-located and its media never leaves a core, so none of the
/// route, envelope or reverse-lane machinery is reached.
pub fn sfu_node_builder(
    ip: IpAddr,
    rng: pulsebeam_runtime::rand::Rng,
    shards: usize,
) -> pulsebeam::node::NodeBuilder {
    let external_addr = SocketAddr::new(ip, RTC_PORT);
    let local_addr = unspecified_addr(ip, RTC_PORT);
    let http_api_addr = unspecified_addr(ip, 7070);

    let mut builder = pulsebeam::node::NodeBuilder::new()
        .workers(shards)
        .local_addr(local_addr)
        .external_addrs(vec![external_addr])
        .rng(rng)
        .with_udp_mode(DEFAULT_SIM_UDP_MODE)
        .with_http_api(http_api_addr)
        .with_key_registry(
            KeyRegistry::new(
                *DEVELOPMENT_PROJECT_ID,
                vec![KeyRegistryEntry {
                    key_id: *DEVELOPMENT_API_KEY_ID,
                    public_key: *DEVELOPMENT_API_PUBLIC_KEY,
                }],
            )
            .expect("development registry is valid"),
        )
        .with_current_runtime()
        .sim_utc_clock(crate::sim_unix_nanos);
    if shards > 1 {
        builder = builder.room_partition_size(1).round_robin_rooms();
    }
    builder
}

pub fn network(seed: u64, stop: Duration) -> pulsebeam_sim_net::Config {
    pulsebeam_sim_net::Config {
        seed,
        stop,
        latency: Duration::ZERO..=Duration::from_millis(100),
        ..Default::default()
    }
}

pub fn run_sim_or_timeout(
    sim: &mut pulsebeam_sim_net::Driver,
    timeout: Duration,
) -> pulsebeam_sim_net::Result<()> {
    let start = Instant::now();

    loop {
        if start.elapsed() > timeout {
            return Err(format!(
                "Simulation did not complete within {timeout:?} (wall-clock); aborting."
            )
            .into());
        }

        let is_finished = native::step(sim)?;
        if is_finished {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod default_profile_tests {
    use super::*;

    #[test]
    fn default_profile_is_the_production_like_failure_matrix() {
        const { assert!(DEFAULT_SIM_SHARDS > 1) };
        assert_eq!(DEFAULT_SIM_UDP_MODE, UdpMode::Batch);

        let link = LinkProfile::default();
        assert!(link.loss > 0.0);
        assert!(link.loss_model.is_some());
        assert!(link.feedback.is_some());
        assert!(link.reorder.probability > Reorder::NONE.probability);
        assert!(link.reorder.delay > Reorder::NONE.delay);
        assert!(link.duplicate > 0.0);
    }
}

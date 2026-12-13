use std::{fs, io::ErrorKind};

use anyhow::Context;

#[derive(serde::Serialize)]
pub(in crate::tests) struct MediaClaim {
    pub predicate: &'static str,
    pub source_endpoint: &'static str,
    pub receiver_endpoint: &'static str,
    pub direction: &'static str,
    pub path: &'static str,
    pub grade: &'static str,
    pub codec: &'static str,
    pub structure: &'static str,
    pub admission: &'static str,
    pub startup: &'static str,
    pub protection: &'static str,
    pub fault: &'static str,
    pub sample_min_frames: usize,
}

pub(in crate::tests) fn direct_matches(split: bool) -> u64 {
    pulsebeam::sim_metrics::routing_counter(if split {
        "direct_match_split_owners"
    } else {
        "direct_match_same_owner"
    })
}

pub(in crate::tests) fn assert_direct_delivery(split: bool, before: u64) {
    let installed = direct_matches(split);
    assert!(
        installed > before,
        "no new {} match: {installed} vs {before}",
        local_path(split)
    );
    assert_eq!(
        pulsebeam::sim_metrics::routing_counter("fabric_rtp_enqueued"),
        0,
        "media went through the compiled route"
    );
    assert!((1..=1_232).contains(&pulsebeam::sim_metrics::fabric_udp_submission_peak()));
}

pub(in crate::tests) const fn local_path(cross_shard: bool) -> &'static str {
    if cross_shard {
        "cross-shard"
    } else {
        "same-shard"
    }
}

pub(in crate::tests) fn emit(claim: MediaClaim) -> anyhow::Result<()> {
    // The runner supplies a private output path to each isolated libtest case.
    let Some(path) = std::env::var_os("PULSEBEAM_SIM_MEDIA_CLAIMS") else {
        return Ok(());
    };
    let mut claims: Vec<serde_json::Value> = match fs::read(&path) {
        Ok(data) => serde_json::from_slice(&data).context("read reached media claim list")?,
        Err(error) if error.kind() == ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error).context("open reached media claim list"),
    };
    anyhow::ensure!(claim.sample_min_frames > 0, "empty media claim sample");
    claims.push(serde_json::to_value(claim)?);
    fs::write(path, serde_json::to_vec(&claims)?).context("write reached media claim list")
}

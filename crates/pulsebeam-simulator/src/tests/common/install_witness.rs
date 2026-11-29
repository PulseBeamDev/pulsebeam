use std::io::{Read, Seek};

use serde_json::{Value, json};
use tracing_subscriber::{Layer, layer::SubscriberExt};

pub(in crate::tests) fn publish_install_witness(
    carrier: &str,
    scenario: impl FnOnce(),
) -> anyhow::Result<()> {
    let mut log = tempfile::tempfile()?;
    let subscriber = tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .json()
            .with_current_span(false)
            .with_span_list(false)
            .with_writer(log.try_clone()?)
            .with_filter(tracing_subscriber::filter::filter_fn(|meta| {
                meta.target() == "pulsebeam::admission_refinement"
            })),
    );
    tracing::subscriber::with_default(subscriber, scenario);
    log.rewind()?;
    let mut records = String::new();
    log.read_to_string(&mut records)?;
    let events = records
        .lines()
        .map(|line| Ok(serde_json::from_str::<Value>(line)?["fields"].clone()))
        .collect::<anyhow::Result<Vec<_>>>()?;
    println!(
        "\n[admission-refinement] {}",
        json!({ "carrier": carrier, "events": events })
    );
    Ok(())
}

use std::io::{Read, Seek};

use anyhow::Context;
use serde_json::Value;
use tracing_subscriber::{Layer, layer::SubscriberExt};

pub(in crate::tests) fn publish_install_witness(
    scenario: impl FnOnce() -> anyhow::Result<Value>,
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
    let result = tracing::subscriber::with_default(subscriber, scenario);
    log.rewind()?;
    let mut records = String::new();
    log.read_to_string(&mut records)?;
    let mut witness = result.with_context(|| records.clone())?;
    let events = records
        .lines()
        .map(|line| Ok(serde_json::from_str::<Value>(line)?["fields"].clone()))
        .collect::<anyhow::Result<Vec<_>>>()?;
    witness["events"] = Value::Array(events);
    println!("\n[admission-refinement] {witness}");
    Ok(())
}

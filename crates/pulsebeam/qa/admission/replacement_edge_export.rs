//! Export the reachable labelled graph from the stable erasure of the checked owner.
//! No transition logic lives here. State and label IDs are zero-based indices
//! into `states` and `labels`. `edges` contains [pre, label, post] including
//! self-loops; missing entries mean disabled. There is no implicit stutter.
//! A stamp is [attempt, predecessor, generation]. Optional state fields use
//! null or tuples: pending [candidate, predecessor, pin], reserved [candidate,
//! attempt], batch [stamp, requested, observed, failed, retired], retirement
//! [stamp, observed], installed [reservation, retirement]. Pins and revisions
//! are indexed by peer; issued keys are [shard, stamp]. Set members are IDs.
//! Run the binary with an absolute output path to reproduce the artifact.

pub mod replacement_relation;

use replacement_relation::{
    EDGE_LABEL_COUNT, EdgeAction, EdgeStamp, EdgeState, edge_init, edge_issued_key, edge_label,
    edge_next,
};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

fn stamp(t: EdgeStamp) -> [u32; 3] {
    [t.attempt, t.predecessor, t.generation]
}

fn members(bits: impl IntoIterator<Item = bool>) -> Vec<usize> {
    bits.into_iter()
        .enumerate()
        .filter_map(|(i, bit)| bit.then_some(i))
        .collect()
}

fn optional<T>(value: Option<T>, render: impl FnOnce(T) -> String) -> String {
    value.map_or_else(|| "null".into(), render)
}

fn label(a: EdgeAction) -> String {
    use EdgeAction::*;
    match a {
        PeerView(p, f, r) => format!(r#"["PeerView", {p}, {f}, {r}]"#),
        Offer(c, ok) => format!(r#"["Offer", {c}, {ok}]"#),
        Reserve => r#"["Reserve"]"#.into(),
        RevokeProof => r#"["RevokeProof"]"#.into(),
        RequestCutoff(i, g) => format!(r#"["RequestCutoff", {i}, {g}]"#),
        ObserveCutoff(i, t, ok) => format!(r#"["ObserveCutoff", {i}, {:?}, {ok}]"#, stamp(t)),
        RetryCutoff => r#"["RetryCutoff"]"#.into(),
        RetirePredecessor => r#"["RetirePredecessor"]"#.into(),
        Abort => r#"["Abort"]"#.into(),
        Commit => r#"["Commit"]"#.into(),
    }
}

fn state(s: EdgeState) -> String {
    let issued: Vec<_> = s
        .issued
        .into_iter()
        .enumerate()
        .filter_map(|(slot, bit)| {
            bit.then(|| {
                let (shard, t) = edge_issued_key(slot as u32);
                format!("[{shard}, {:?}]", stamp(t))
            })
        })
        .collect();
    let pending = optional(s.pending, |p| {
        format!(
            "[{}, {}, [{}, {}]]",
            p.candidate, p.predecessor, p.pin.0, p.pin.1
        )
    });
    let reserved = optional(s.reserved, |r| format!("[{}, {}]", r.candidate, r.attempt));
    let batch = optional(s.batch, |b| {
        format!(
            "[{:?}, {:?}, {:?}, {:?}, {}]",
            stamp(b.stamp),
            members([b.requested.0, b.requested.1]),
            members([b.observed.0, b.observed.1]),
            members([b.failed.0, b.failed.1]),
            b.retired
        )
    });
    let retirement = optional(s.retirement, |r| {
        format!(
            "[{:?}, {:?}]",
            stamp(r.stamp),
            members([r.observed.0, r.observed.1])
        )
    });
    let installed = optional(s.installed, |i| {
        format!(
            "[[{}, {}], [{:?}, {:?}]]",
            i.reservation.candidate,
            i.reservation.attempt,
            stamp(i.retirement.stamp),
            members([i.retirement.observed.0, i.retirement.observed.1])
        )
    });
    format!(
        concat!(
            r#"{{"current": {}, "live": {:?}, "attempt": {}, "pending": {}, "reserved": {}, "#,
            r#""proof_current": {}, "fresh": {:?}, "revisions": {:?}, "generation": {}, "batch": {}, "#,
            r#""issued": [{}], "retirement": {}, "installed": {}}}"#
        ),
        s.current,
        members([s.live.0, s.live.1, s.live.2]),
        s.attempt,
        pending,
        reserved,
        s.proof_current,
        members([s.fresh.0, s.fresh.1]),
        [s.revisions.0, s.revisions.1],
        s.generation,
        batch,
        issued.join(", "),
        retirement,
        installed,
    )
}

fn write_rows<T>(
    out: &mut impl Write,
    rows: impl IntoIterator<Item = T>,
    render: impl Fn(T) -> String,
) -> io::Result<()> {
    let mut separator = "\n";
    for row in rows {
        write!(out, "{separator}{}", render(row))?;
        separator = ",\n";
    }
    Ok(())
}

fn export(path: &Path) -> io::Result<()> {
    let actions: Vec<_> = (0..EDGE_LABEL_COUNT).map(edge_label).collect();
    let init = edge_init();
    let mut states = vec![init];
    let mut ids = HashMap::from([(init, 0)]);
    let mut edges = Vec::new();
    let mut pre = 0;
    while pre < states.len() {
        for (label, &action) in actions.iter().enumerate() {
            if let Some(next) = edge_next(states[pre], action) {
                let post = *ids.entry(next).or_insert_with(|| {
                    states.push(next);
                    states.len() - 1
                });
                edges.push([pre, label, post]);
            }
        }
        pre += 1;
    }

    let labels: Vec<_> = actions.into_iter().map(label).collect();
    assert_eq!(labels.iter().collect::<HashSet<_>>().len(), labels.len());
    let normalized: Vec<_> = states.into_iter().map(state).collect();
    assert_eq!(
        normalized.iter().collect::<HashSet<_>>().len(),
        normalized.len()
    );

    let mut out = BufWriter::new(File::create(path)?);
    write!(
        out,
        concat!(
            r#"{{"schema":"pulsebeam.replacement-edge-view/v1","domain":"replacement-safety-2-1-2","#,
            r#""peers":[0,1],"shards":[0,1],"candidates":[1,2],"incumbent":0,"#,
            r#""max_attempts":2,"max_revision":1,"max_generation":2,"init":0,"labels":["#
        )
    )?;
    write_rows(&mut out, labels, |row| row)?;
    write!(out, "\n],\n\"states\":[")?;
    write_rows(&mut out, normalized, |row| row)?;
    write!(out, "\n],\n\"edges\":[")?;
    write_rows(&mut out, &edges, |row| format!("{row:?}"))?;
    writeln!(out, "\n]}}")?;
    out.flush()?;
    eprintln!(
        "exported {} reachable states and {} labelled edges",
        ids.len(),
        edges.len()
    );
    Ok(())
}

fn main() -> io::Result<()> {
    let mut args = std::env::args_os().skip(1);
    if let Some(path) = args.next() {
        assert!(args.next().is_none(), "expected exactly one output path");
        export(Path::new(&path))
    } else {
        // checked_proof qualifies the exact source used by this stable binary.
        let root = PathBuf::from(std::env::var_os("HOME").expect("qualification output root"));
        export(&root.join("replacement-edge-view.json"))?;
        io::stdout().write_all(include_bytes!("replacement_relation.rs"))
    }
}

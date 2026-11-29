"""Check the executable mesh search against the independent simple-path specification."""

from checked_proof import Claim, run_claim


POST = "shortest_paths_complete(g, source, result@)"

if __name__ == "__main__":
    run_claim(Claim(
        owner="//crates/pulsebeam:mesh_path_proof",
        source_path="crates/pulsebeam/src/cluster/mesh/search.rs",
        function="shortest_paths",
        spec_checks=("distance", "MAX_MEMBERS"),
        exec_checks=("bilateral_weight", "precedes", "extend", "choose_next", "relax", "initialize"),
        proof_checks=(
            "append_tie", "prefix_path", "prefix_cheaper", "differing_hop", "no_worse_transitive", "unique_minimum",
            "enter_frontier", "cut", "remove_vertex", "distance_bound", "path_bound", "legal_extension",
            "certify_choice", "mark_choice", "finish",
        ),
        source_attributes=(
            "#[trigger]",
            '#[allow(clippy::indexing_slicing, reason = "Verus proves all indices are in bounds")]',
            '#[allow(clippy::indexing_slicing, clippy::unwrap_used, reason = "Verus proves bounds and label presence")]',
        ),
        postcondition=POST + ",",
        false_postcondition=POST + " && result@[source as int].is_none(),",
        property_name="terminating exact minimum simple paths and reachability, including lexicographic ties",
        domain="directed graphs with up to 64 members, nonzero u16 edge weights, and router-only interior hops",
        trust=(
            "pinned vstd Vec, Seq and Set specifications",
            "Graph orders unique members by NodeId, looks up exact incarnations and supplies role adjacency and the directed filter",
        ),
    ))

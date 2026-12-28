"""Shared pinned browser runner configuration, with owner-specific fixture inputs."""

load("@crates//:defs.bzl", "aliases", "crate_deps", "crate_edition")
load("@rules_rust//rust:defs.bzl", "rust_test")

def browser_test(name, source, assets, env, contracts = [], live = False, interop = False, features = [], host_crates = []):
    rust_test(
        name = name,
        crate_root = source,
        srcs = [source] + native.glob(["tests/support/**/*.rs"], exclude = ([] if live else ["tests/support/destination.rs"]) + ([] if interop else ["tests/support/webrtc.rs", "tests/support/native.rs", "tests/support/placement.rs"])),
        compile_data = contracts,
        crate_features = features,
        edition = crate_edition(),
        rustc_env_files = [":cargo_env"],
        lint_config = ":lints",
        aliases = aliases(normal = True, normal_dev = True, proc_macro = True, proc_macro_dev = True) | ({"//agents/pulsebeam-agent-core:pulsebeam-agent-core": "agent_core"} if live else {}),
        deps = crate_deps(["serde", "serde_json", "thirtyfour", "tokio"] + host_crates) + [
            "//crates/pulsebeam-core:pulsebeam-core",
            "//server/rust:pulsebeam-server",
        ] + ([
            "//agents/pulsebeam-agent-core:pulsebeam-agent-core",
            "//agents/pulsebeam-agent-native:pulsebeam-agent-native-udp",
            "//agents/pulsebeam-agent-native:packet_client-udp",
            "//crates/pulsebeam-proto:pulsebeam-proto-json",
            "//crates/pulsebeam:native_fixture",
            "//crates/pulsebeam:pulsebeam",
            "//crates/pulsebeam-runtime:pulsebeam-runtime",
        ] if live else []) + ([
            "//crates/pulsebeam-rtc/simulation:pulsebeam-rtc-simulation",
            "//crates/pulsebeam-rtc/simulation:webrtc_peer",
            "@crates//:reqwest",
            "//crates/pulsebeam-testdata",
        ] if interop else []),
        data = assets + [
            ":logged_chromedriver",
            "@browser_chromium//:executable",
            "@browser_chromedriver//:executable",
        ],
        env = dict(env, **{
            "PULSEBEAM_BROWSER_BINARY": "$(rootpath @browser_chromium//:executable)",
            "PULSEBEAM_DRIVER_BINARY": "$(rootpath :logged_chromedriver)",
            "PULSEBEAM_CHROMEDRIVER_BINARY": "$(rootpath @browser_chromedriver//:executable)",
            # Chromium creates a Unix socket under TMPDIR, whose path is limited
            # to 108 bytes. Remote action temp paths can exceed that limit.
            "TMPDIR": "/tmp",
        }),
        # At most two Chromium sessions and one Tokio worker per case. The live
        # destination uses one dedicated current-thread runtime per session.
        args = ["--test-threads=2"],
        tags = ["slow", "cpu:4"],
        exec_properties = {"cpu_count": "4", "memory_kb": str(4 * 1024 * 1024)},
        size = "large",
    )

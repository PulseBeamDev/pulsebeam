"""Give each offline capture its own declared runfiles and test cache key."""

load("@rules_python//python:defs.bzl", "py_test")

_EXPORT = "//agents/pulsebeam-agent-quic:codec_rtp_export"
_RECEIVER = "//crates/pulsebeam-libwebrtc-sys:codec_receive"
_PYTHON = "@codec_authoring_tools//:bin/python3"
_MAIN = "scripts/codec_interop.py"
_SOURCES = [
    _MAIN,
    "scripts/observe_opus_rtp.py",
    "scripts/observe_single_video.py",
    "scripts/observe_vp9_corpus.py",
    "scripts/observe_vp9_pilot.py",
]


def _check(name, codec, fixture, inputs, receiver = None):
    py_test(
        name = name,
        srcs = _SOURCES,
        main = _MAIN,
        args = ["--python", "$(rootpath %s)" % _PYTHON, "$(rootpath %s)" % _EXPORT, codec, "$(rootpath %s)" % fixture] + (
            ["--receive", "$(rootpath %s)" % receiver] if receiver else []
        ),
        data = [_PYTHON, _EXPORT] + inputs + ([receiver] if receiver else []),
        size = "small",
        tags = ["no-remote-exec"],
        target_compatible_with = ["@platforms//os:linux", "@platforms//cpu:x86_64"],
    )


def codec_interop():
    """Select only retained wire captures, never inventory rows marked missing."""
    tests = []
    families = {"av1-v1": "AV1", "h264-v1": "H264", "vp8-v1": "VP8", "vp9-v1": "VP9", "vp9-pilot": "VP9"}
    for wire in native.glob(["fixtures/%s/*/wire.bin" % family for family in families]):
        _, family, mode, _ = wire.split("/")
        codec = families[family]
        folder = "fixtures/%s/%s/" % (family, mode)
        files = ["wire.bin", "wire.tsv", "encoded.tsv", "observations.json"] + (
            ["encoded.bin"] if family == "vp9-pilot" else ["faults.json"]
        )
        name = "codec_interop_%s_%s" % (codec.lower(), mode.lower())
        _check(name, codec, wire, [folder + file for file in files], _RECEIVER)
        tests.append(":" + name)
    opus_fixture = "fixtures/opus-v1/rtp.json"
    _check("codec_interop_opus", "OPUS", opus_fixture, [opus_fixture, "fixtures/opus-v1/observations.json"] + [
        pattern % source
        for source in ("quality_a0_48k_mono", "quality_a1_48k_mono")
        for pattern in ("src/%s.opus", "fixtures/opus-v1/%s/wire.bin", "fixtures/opus-v1/%s/wire.tsv")
    ])
    native.test_suite(name = "codec_interop", tests = tests + [":codec_interop_opus"])

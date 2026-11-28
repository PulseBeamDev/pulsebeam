"""Verify the published OCI layout and release payload without a container daemon."""

import argparse
import gzip
import hashlib
import json
import os
from pathlib import Path
import re
import tarfile

from release.archive_contract import sha256


def descriptor_blob(layout, descriptor):
    digest = descriptor["digest"]
    assert re.fullmatch(r"sha256:[0-9a-f]{64}", digest), digest
    path = layout / "blobs" / "sha256" / digest.split(":", 1)[1]
    assert path.stat().st_size == descriptor["size"], f"blob size differs: {digest}"
    assert "sha256:" + sha256(path) == digest, f"blob digest differs: {digest}"
    return path


def image(layout):
    assert json.loads((layout / "oci-layout").read_text())["imageLayoutVersion"] == "1.0.0"
    index = json.loads((layout / "index.json").read_text())
    assert index["schemaVersion"] == 2
    [image_ref] = index["manifests"]
    manifest = json.loads(descriptor_blob(layout, image_ref).read_text())
    assert manifest["schemaVersion"] == 2
    config = json.loads(descriptor_blob(layout, manifest["config"]).read_text())
    assert (config["os"], config["architecture"]) == ("linux", "amd64")
    assert config["rootfs"]["type"] == "layers"
    assert len(config["rootfs"]["diff_ids"]) == len(manifest["layers"])
    return image_ref, manifest, config


def runtime(config):
    settings = config["config"]
    assert settings["Entrypoint"] == ["/app/pulsebeam"], "wrong entrypoint"
    assert settings["WorkingDir"] == "/app", "wrong working directory"
    assert settings["User"] == "65532:65532", "wrong runtime user"
    assert settings["ExposedPorts"] == {port: {} for port in ("3478/udp", "3478/tcp", "7070/tcp")}, "wrong exposed ports"


def payload(layer, diff_id, built_binary):
    with layer.open("rb") as source:
        compressed = source.read(2) == b"\x1f\x8b"
    if compressed:
        with gzip.open(layer, "rb") as source:
            unpacked = hashlib.file_digest(source, "sha256").hexdigest()
    else:
        unpacked = sha256(layer)
    assert diff_id == "sha256:" + unpacked, "application layer diff ID differs"
    with tarfile.open(layer, "r:*") as tar:
        records = [(m.name.removeprefix("./").rstrip("/"), m) for m in tar]
        entries = dict(records)
        assert len(entries) == len(records), "duplicate application layer member"
        assert set(entries) - {"", "."} == {"app", "app/pulsebeam"}, "unexpected application layer members"
        assert entries["app"].isdir()
        server = entries["app/pulsebeam"]
        assert server.isfile() and server.mode == 0o755 and (server.uid, server.gid) == (65532, 65532)
        with tar.extractfile(server) as source:
            digest = hashlib.file_digest(source, "sha256").hexdigest()
    assert digest == sha256(built_binary), "application layer does not contain the release server"
    return digest


def reject(check, failure):
    try:
        check()
    except AssertionError as error:
        assert failure in str(error), error
    else:
        raise AssertionError(f"negative control passed: {failure}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for option in ("image", "base", "binary"):
        parser.add_argument("--" + option, required=True, type=Path)
    args = parser.parse_args()
    base_ref, base, base_config = image(args.base)
    image_ref, manifest, config = image(args.image)
    runtime(config)
    assert len(manifest["layers"]) == len(base["layers"]) + 1, "expected one application layer"
    for base_layer, layer in zip(base["layers"], manifest["layers"][:-1], strict=True):
        assert (base_layer["digest"], base_layer["size"]) == (layer["digest"], layer["size"]), "base layer changed"
        descriptor_blob(args.image, layer)
    diff_ids = config["rootfs"]["diff_ids"]
    assert diff_ids[:-1] == base_config["rootfs"]["diff_ids"], "base diff IDs changed"
    layer = manifest["layers"][-1]
    digest = payload(descriptor_blob(args.image, layer), diff_ids[-1], args.binary)
    reject(lambda: runtime(config | {"config": config["config"] | {"User": "0:0"}}), "wrong runtime user")
    reject(lambda: descriptor_blob(args.image, layer | {"size": layer["size"] + 1}), "blob size differs")
    receipt = {
        "platform": "linux/amd64", "base_manifest": base_ref["digest"], "image_manifest": image_ref["digest"],
        "config": manifest["config"]["digest"], "application_layer": layer["digest"], "binary_sha256": digest,
        "controls": ["configured-nonroot-entrypoint", "root-user-refused", "bad-blob-size-refused"],
    }
    (Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]) / "oci-artifact-receipt.json").write_text(
        json.dumps(receipt, indent=2, sort_keys=True) + "\n",
    )


if __name__ == "__main__":
    main()

"""Identity and extraction helpers for tests of the built distribution."""

import hashlib
import platform
from pathlib import Path
import shutil
import tarfile


def sha256(path):
    with Path(path).open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def native_target():
    machine = platform.machine()
    assert platform.system() == "Linux" and machine in {"x86_64", "aarch64"}, machine
    return machine + "-unknown-linux-gnu"


def archive_path(local):
    return local / f"pulsebeam-{native_target()}.tar.xz"


def verify_checksum(path):
    reported = path.with_name(path.name + ".sha256").read_text().split()
    digest = sha256(path)
    if reported != [digest, path.name]:
        raise ValueError(f"invalid checksum for {path.name}")
    return digest


def archive_binary(archive, *, out=None, binary="pulsebeam", documents=("LICENSE", "README.md")):
    stem = archive.name.removesuffix(".tar.xz")
    with tarfile.open(archive, "r:xz") as bundle:
        members = [(member.name.removeprefix("./").rstrip("/"), member) for member in bundle]
        entries = {name: member for name, member in members}
        assert len(entries) == len(members), "duplicate archive member"
        assert set(entries) - {"", "."} == {stem, *(f"{stem}/{item}" for item in (binary, *documents))}
        assert entries[stem].isdir()
        assert all(member.mtime == 0 for member in entries.values())
        for item in (binary, *documents):
            member = entries[f"{stem}/{item}"]
            assert member.isfile() and member.mode == (0o755 if item == binary else 0o644), member
        with bundle.extractfile(entries[f"{stem}/{binary}"]) as source:
            if out is None:
                return hashlib.file_digest(source, "sha256").hexdigest()
            with out.open("xb") as destination:
                shutil.copyfileobj(source, destination)
        out.chmod(0o755)
        return sha256(out)

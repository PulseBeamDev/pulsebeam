"""Private NativeLink credentials and authenticated HTTP/2 readiness."""

import os
from pathlib import Path
import re
import shutil
import socket
import ssl
import stat
import subprocess
import tempfile


LOOPBACK = "127.0.0.1"
CA = "ca.pem"
SERVER_CERT = "server.pem"
SERVER_KEY = "server.key"
CLIENT_CERT = "client.pem"
CLIENT_KEY = "client.key"
FILES = (CA, SERVER_CERT, SERVER_KEY, CLIENT_CERT, CLIENT_KEY)
LIFETIME_DAYS = "3650"
RENEW_SECONDS = 30 * 24 * 60 * 60
GENERATION = re.compile(r"gen-[a-z0-9_]{8}")
PREFACE = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\x00\x00\x00\x04\x00\x00\x00\x00\x00"


class TLSError(ValueError):
    pass


def private_directory(directory):
    info = directory.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or stat.S_IMODE(info.st_mode) != 0o700:
        raise TLSError(f"Unsafe directory {directory}: expected an owned mode 0700 directory, not a symlink")


def open_private(path, flags):
    fd = os.open(path, flags | os.O_NOFOLLOW | os.O_CLOEXEC | os.O_NONBLOCK, 0o600)
    info = os.fstat(fd)
    if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
        os.close(fd)
        raise TLSError(f"Unsafe file {path}: expected an owned private regular file, not a symlink")
    return fd


def atomic_write_private(path, content):
    fd, name = tempfile.mkstemp(prefix=f".{path.name}-", dir=path.parent)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as stream:
            stream.write(content)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(name, path)
    finally:
        Path(name).unlink(missing_ok=True)


def validate_paths(directory):
    if not directory.is_absolute() or any(char in str(directory) for char in "$\r\n"):
        raise TLSError("TLS directory must be absolute, without '$' or line breaks")
    private_directory(directory)
    for name in FILES:
        os.close(open_private(directory / name, os.O_RDONLY))
    return directory


def read_current(root):
    private_directory(root)
    try:
        fd = open_private(root / "current", os.O_RDONLY)
    except FileNotFoundError:
        return None
    with os.fdopen(fd, encoding="ascii") as stream:
        name = stream.read(64).rstrip("\n")
    if not GENERATION.fullmatch(name):
        raise TLSError(f"Invalid TLS generation pointer in {root}")
    return validate_paths(root / name)


def openssl(*args, cwd=None, check=True):
    result = subprocess.run(["openssl", *args], cwd=cwd, umask=0o077, stdin=subprocess.DEVNULL,
                            capture_output=True, text=True, timeout=15)
    if check and result.returncode:
        raise TLSError(f"OpenSSL {args[0]} failed: {result.stderr.strip()}")
    return result


def require_openssl():
    version = openssl("version").stdout if shutil.which("openssl") is not None else ""
    if not re.match(r"OpenSSL [34]\.[0-9]+\.[0-9]+(?:-[A-Za-z0-9]+)?(?:\s|$)", version):
        raise TLSError("OpenSSL 3 or 4 is required for managed NativeLink bootstrap")


def client_context(directory, *, cert=True, ca=None):
    context = ssl.create_default_context(cafile=str(ca or directory / CA))
    context.set_alpn_protocols(["h2"])
    if cert:
        context.load_cert_chain(directory / CLIENT_CERT, directory / CLIENT_KEY, password="")
    return context


def validate_certificates(directory, *, allow_expired=False):
    time_policy = ("-no_check_time",) if allow_expired else ("-x509_strict",)
    openssl("verify", *time_policy, "-CAfile", CA, "-purpose", "sslserver", "-verify_ip", LOOPBACK, SERVER_CERT, cwd=directory)
    openssl("verify", *time_policy, "-CAfile", CA, "-purpose", "sslclient", CLIENT_CERT, cwd=directory)
    client_context(directory)
    server_certificate(directory)


def server_certificate(directory):
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(directory / SERVER_CERT, directory / SERVER_KEY, password="")
    return ssl.PEM_cert_to_DER_cert((directory / SERVER_CERT).read_text(encoding="ascii"))


def generate(root):
    directory = Path(tempfile.mkdtemp(prefix="gen-", dir=root))
    try:
        openssl("req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-noenc",
                "-days", LIFETIME_DAYS, "-subj", "/CN=PulseBeam NativeLink private CA", "-keyout", "ca.key", "-out", CA,
                "-addext", "basicConstraints=critical,CA:TRUE,pathlen:0",
                "-addext", "subjectKeyIdentifier=hash",
                "-addext", "keyUsage=critical,keyCertSign,cRLSign", cwd=directory)
        for leaf, usage, san in (("server", "serverAuth", f"subjectAltName=IP:{LOOPBACK}\n"),
                                 ("client", "clientAuth", "")):
            ext = directory / f"{leaf}.ext"
            with os.fdopen(open_private(ext, os.O_WRONLY | os.O_CREAT | os.O_EXCL), "w") as stream:
                stream.write("authorityKeyIdentifier=keyid:always\n")
                stream.write(f"basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage={usage}\n{san}")
            openssl("req", "-new", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-noenc",
                    "-subj", f"/CN=PulseBeam NativeLink {leaf}", "-keyout", f"{leaf}.key", "-out", f"{leaf}.csr", cwd=directory)
            openssl("x509", "-req", "-in", f"{leaf}.csr", "-CA", CA, "-CAkey", "ca.key",
                    "-days", LIFETIME_DAYS, "-extfile", ext.name, "-out", f"{leaf}.pem", cwd=directory)
        (directory / "ca.key").unlink()
        for name in ("server", "client"):
            for suffix in ("csr", "ext"):
                (directory / f"{name}.{suffix}").unlink()
        validate_paths(directory)
        validate_certificates(directory)
        return directory
    except BaseException:
        shutil.rmtree(directory)
        raise


def prepare(root):
    """Under the startup lock, with the service stopped, return a current generation."""
    require_openssl()
    root.mkdir(mode=0o700, exist_ok=True)
    previous = read_current(root)
    if previous is not None:
        # Only rotate an intact generation. A stopped, expired one can still be renewed.
        validate_certificates(previous, allow_expired=True)
        # Older OpenSSL defaults could issue leaves without an authority key identifier.
        strict = openssl("verify", "-x509_strict", "-no_check_time", "-CAfile", CA, SERVER_CERT, CLIENT_CERT,
                         cwd=previous, check=False)
        if strict.returncode == 0 and all(
            openssl("x509", "-checkend", str(RENEW_SECONDS), "-noout", "-in", cert,
                    cwd=previous, check=False).returncode == 0 for cert in (CA, SERVER_CERT, CLIENT_CERT)
        ):
            validate_certificates(previous)
            return previous
    directory = generate(root)
    atomic_write_private(root / "current", directory.name + "\n")
    return directory


def verify_http2(port, context, expected_certificate=None):
    with socket.create_connection((LOOPBACK, port), timeout=1) as tcp:
        with context.wrap_socket(tcp, server_hostname=LOOPBACK) as conn:
            if expected_certificate is not None and conn.getpeercert(binary_form=True) != expected_certificate:
                raise TLSError(f"NativeLink at {LOOPBACK}:{port} is not using the published server certificate")
            if conn.selected_alpn_protocol() != "h2":
                raise TLSError(f"NativeLink at {LOOPBACK}:{port} did not negotiate h2")
            # With TLS 1.3 the client can finish its handshake before the server
            # rejects its credentials. Require a server HTTP/2 SETTINGS frame.
            conn.sendall(PREFACE)
            header = bytearray()
            while len(header) < 9:
                chunk = conn.recv(9 - len(header))
                if not chunk:
                    break
                header.extend(chunk)
            if len(header) != 9 or header[3] != 4 or header[5:] != bytes(4):
                raise TLSError(f"NativeLink at {LOOPBACK}:{port} did not accept the authenticated HTTP/2 session")

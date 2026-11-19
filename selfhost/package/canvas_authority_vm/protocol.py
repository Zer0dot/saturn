"""Closed receipts and private desktop URL capture for the managed VM check."""

import hashlib
import json
import os
import re
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

SHA = re.compile(r"[0-9a-f]{40}")
DIGEST = re.compile(r"sha256:[0-9a-f]{64}")


def literal_sha(value):
    if not isinstance(value, str) or not SHA.fullmatch(value):
        raise ValueError("expected literal source SHA")
    return value


def fingerprint(path):
    path = Path(path)
    with path.open("rb") as stream:
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
    return {"sha256": digest, "bytes": path.stat().st_size}


def capture_url(url, base_url, destination):
    expected, actual = urlsplit(base_url), urlsplit(url)
    if (expected.scheme != "http" or expected.hostname != "localhost"
            or expected.username or expected.password or expected.path not in ("", "/")
            or expected.query or expected.fragment or not expected.port):
        raise ValueError("invalid launcher origin")
    if (actual.scheme, actual.netloc, actual.path, actual.query) != (
            expected.scheme, expected.netloc, expected.path, ""):
        raise ValueError("unexpected launcher URL")
    fragment = parse_qs(actual.fragment, strict_parsing=True)
    if set(fragment) != {"operator"} or len(fragment["operator"]) != 1:
        raise ValueError("missing launcher authority")
    token = fragment["operator"][0]
    if not re.fullmatch(r"[A-Za-z0-9_-]{16,512}", token):
        raise ValueError("invalid launcher authority")
    fd = os.open(destination, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "w") as stream:
        stream.write(url)


def checked_browser_receipt(raw, required):
    # Only fixed check names and booleans cross the private receipt boundary.
    if not required or len(set(required)) != len(required):
        raise ValueError("invalid required check contract")
    if not isinstance(raw, dict) or raw.get("schema") != 1:
        raise ValueError("invalid browser receipt schema")
    if (raw.get("passed") is not True
            or not re.fullmatch(r"[0-9]+(?:\.[0-9]+){1,3}", str(raw.get("chromium", "")))
            or not re.fullmatch(r"[0-9a-f]{64}", str(raw.get("served_wasm_sha256", "")))):
        raise ValueError("invalid browser artifact identity")
    checks = raw.get("checks")
    if not isinstance(checks, dict) or set(checks) != set(required):
        raise ValueError("missing or unexpected browser checks")
    if any(value is not True for value in checks.values()):
        raise ValueError("browser check did not pass")
    return {name: True for name in required}


def checked_image(raw_manifest, raw_config, expected_sha):
    manifest = json.loads(raw_manifest)
    config = json.loads(raw_config)
    if manifest.get("mediaType") not in (
            "application/vnd.oci.image.manifest.v1+json",
            "application/vnd.docker.distribution.manifest.v2+json"):
        raise ValueError("expected single-platform image manifest")
    config_digest = manifest.get("config", {}).get("digest", "")
    if (not DIGEST.fullmatch(config_digest)
            or config_digest != "sha256:" + hashlib.sha256(raw_config).hexdigest()):
        raise ValueError("config digest mismatch")
    labels = config.get("config", {}).get("Labels", {})
    if (config.get("architecture") != "amd64" or config.get("os") != "linux"
            or labels.get("org.opencontainers.image.revision") != literal_sha(expected_sha)):
        raise ValueError("wrong image source or platform")
    layers = manifest.get("layers", [])
    if not layers or any(not DIGEST.fullmatch(layer.get("digest", "")) for layer in layers):
        raise ValueError("invalid image layers")
    allowed = {"application/vnd.oci.image.layer.v1.tar+gzip",
               "application/vnd.docker.image.rootfs.diff.tar.gzip",
               "application/vnd.oci.image.layer.v1.tar",
               "application/vnd.docker.image.rootfs.diff.tar"}
    if any(layer.get("mediaType") not in allowed for layer in layers):
        raise ValueError("unsupported launcher layer compression")
    return {"manifest_digest": "sha256:" + hashlib.sha256(raw_manifest).hexdigest(),
            "config_digest": config_digest, "revision": expected_sha,
            "platform": "linux/amd64", "layers": len(layers)}


def atomic_json(path, value):
    path = Path(path)
    temporary = path.with_suffix(".tmp")
    fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w") as stream:
        json.dump(value, stream, sort_keys=True)
        stream.write("\n")
    os.replace(temporary, path)


if __name__ == "__main__":
    import sys

    try:
        if len(sys.argv) != 2:
            raise ValueError("expected desktop URL")
        capture_url(sys.argv[1], os.environ["CANVAS_BASE_URL"], os.environ["CANVAS_INITIAL_URL_FILE"])
    except Exception:
        sys.exit(1)

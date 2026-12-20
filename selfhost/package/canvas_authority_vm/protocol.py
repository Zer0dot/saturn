"""Literal source, single-platform image and private JSON receipt checks."""

import hashlib
import json
import os
import re
from pathlib import Path

SHA = re.compile(r"[0-9a-f]{40}")
DIGEST = re.compile(r"sha256:[0-9a-f]{64}")


def literal_sha(value):
    if not isinstance(value, str) or not SHA.fullmatch(value):
        raise ValueError("expected literal source SHA")
    return value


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

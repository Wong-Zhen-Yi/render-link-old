#!/usr/bin/env python3
"""Package a trusted pair of release builds for the Render Link updater."""
import argparse
import hashlib
import json
import re
import shutil
import tomllib
from pathlib import Path

from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target", help="OS and Rust architecture, e.g. macos-aarch64")
    parser.add_argument("bin", type=Path, help="directory with both executables")
    parser.add_argument("--output", type=Path, default=Path("target/release-assets"))
    parser.add_argument("--key", type=Path,
                        default=Path.home() / ".config/render-link-signing/release.pem")
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[1]
    version = tomllib.loads((root / "Cargo.toml").read_text())["package"]["version"]
    if not re.fullmatch(r"(windows|macos|linux)-(aarch64|x86_64)", args.target):
        parser.error("expected a supported OS and architecture")
    if not re.fullmatch(r"\d+\.\d+\.\d+", version):
        parser.error("expected a stable package version")
    key = serialization.load_pem_private_key(args.key.read_bytes(), password=None)
    public = bytes.fromhex((root / "src/update/public-key.hex").read_text())
    if not isinstance(key, Ed25519PrivateKey) or key.public_key().public_bytes(
        serialization.Encoding.Raw, serialization.PublicFormat.Raw
    ) != public:
        parser.error("the signing key does not match the pinned public key")

    args.output.mkdir(parents=True, exist_ok=True)
    manifest = {"version": version, "target": args.target}
    suffix = ".exe" if args.target.startswith("windows-") else ""
    for program in ("rl", "render-link"):
        path = args.output / f"{program}-{args.target}{suffix}"
        shutil.copyfile(args.bin / f"{program}{suffix}", path)
        with path.open("rb") as stream:
            manifest[program] = hashlib.file_digest(stream, "sha256").hexdigest()
    data = json.dumps(manifest, sort_keys=True).encode()
    name = f"render-link-{args.target}.json"
    (args.output / name).write_bytes(data)
    (args.output / f"{name}.sig").write_bytes(key.sign(data))
    print(f"Signed {args.target} for v{version} in {args.output}")


if __name__ == "__main__":
    main()

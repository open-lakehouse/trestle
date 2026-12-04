"""A fixture release for testing the deploy action: one function, `hello`,
which authenticates its callers with Neon Auth, and whose `migrate` step is a program in the release's CLI tarball that logs how
it was run to $STEP_LOG. Writes the assets, manifest.json and SHA256SUMS to
the directory given, for `trestle deploy --assets`.

    python3 -I make-release.py <dir> [<target>]
"""

import hashlib
import io
import json
import sys
import tarfile
import zipfile
from pathlib import Path

VERSION = "0.0.1"


def main() -> None:
    out = Path(sys.argv[1])
    target = sys.argv[2] if len(sys.argv) > 2 else "x86_64-unknown-linux-gnu"
    out.mkdir(parents=True, exist_ok=True)
    assets: dict[str, bytes] = {}

    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as z:
        z.writestr("index.mjs", "export default {};\n")
    assets[f"hello-{VERSION}.zip"] = buf.getvalue()

    step = b'#!/bin/sh\necho "$* DATABASE_URL=${DATABASE_URL:+set}" >> "$STEP_LOG"\n'
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz") as tar:
        info = tarfile.TarInfo(f"example-{VERSION}-{target}/migrate")
        info.size = len(step)
        info.mode = 0o755
        tar.addfile(info, io.BytesIO(step))
    cli = f"example-{VERSION}-{target}.tar.gz"
    assets[cli] = buf.getvalue()

    def asset(name: str) -> dict:
        data = assets[name]
        return {"name": name, "sha256": hashlib.sha256(data).hexdigest(), "size": len(data)}

    manifest = {
        "schema": 1,
        "version": VERSION,
        "functions": {
            "hello": {
                "asset": asset(f"hello-{VERSION}.zip"),
                "env": {},
                "secrets": [],
                "database": "neondb",
                "migrate": True,
                "oauthResource": "https://hello.example.com",
                "callers": "neon-auth",
            }
        },
        "cli": {target: asset(cli)},
        "steps": [
            {
                "phase": "migrate",
                "function": "hello",
                "argv": ["migrate", "hello"],
                "env": {"DATABASE_URL": "direct-url"},
            }
        ],
    }
    assets["manifest.json"] = json.dumps(manifest, indent=2).encode()
    sums = "".join(f"{hashlib.sha256(d).hexdigest()}  {n}\n" for n, d in sorted(assets.items()))
    for name, data in assets.items():
        (out / name).write_bytes(data)
    (out / "SHA256SUMS").write_text(sums)


if __name__ == "__main__":
    main()

"""Check the pinned Live Voice distribution and optionally package a native release build."""
import argparse
from hashlib import sha256
import json
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib

from notices import build

ROOT = Path(__file__).resolve().parents[1]
SDK = ROOT / "sdk"


def output(*args):
    return subprocess.check_output(args, cwd=ROOT, text=True, encoding="utf-8").strip()


def require(condition, reason):
    if not condition:
        raise SystemExit(reason)


def check(tag):
    manifest = json.loads((ROOT / "manifest.json").read_bytes())
    package = tomllib.loads((ROOT / "Cargo.toml").read_text("utf-8"))["package"]
    version = package["version"]
    require(package["license"] == "Apache-2.0", "expected Apache-2.0 for Live Voice")
    require(sha256((ROOT / "LICENSE").read_bytes()).hexdigest() ==
            "cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30",
            "missing or modified Apache License 2.0 text")
    number = r"(?:0|[1-9][0-9]*)"
    require(re.fullmatch(rf"{number}\.{number}\.{number}(?:-(?:alpha|beta|rc)(?:\.{number})?)?", version),
            "expected a release version or a numbered preview")
    require(package["name"] == manifest["id"] == "live-voice" and manifest["version"] == version,
            "plugin name or version differs from Cargo.toml")
    require(manifest["api"] == 2 and manifest["runtime"] == "native", "expected a native v2 plugin")
    if tag:
        ref = "refs/tags/" + tag
        require(tag == "v" + version, "release tag differs from plugin version")
        require(output("git", "cat-file", "-t", ref) == "tag", "release tags must be annotated")
        require(output("git", "rev-parse", ref + "^{commit}") == output("git", "rev-parse", "HEAD"),
                "release tag does not point to this commit")

    sdk_commit = output("git", "-C", SDK, "rev-parse", "HEAD")
    require(output("git", "ls-tree", "HEAD", "--", "sdk") == f"160000 commit {sdk_commit}\tsdk",
            "checkout must match the committed SDK gitlink")
    require(not output("git", "-C", SDK, "status", "--porcelain"), "SDK checkout is dirty")
    proto = (SDK / "crates/pcs-plugin-protocol/pcs.proto").read_text("utf-8")
    require(re.search(r"^package\s+pcs\.plugin\.v2;", proto, re.MULTILINE), "expected pcs.plugin.v2")
    print(f"live-voice {version} / SDK {sdk_commit} / API 2 / pcs.plugin.v2")
    return manifest


def pack(manifest, package, binary):
    cli = (sys.executable, "-B", SDK / "pcs_plugin.py")
    with tempfile.TemporaryDirectory() as work:
        # macOS TMPDIR may start at /var -> /private/var. Resolve only our fresh staging directory.
        staging = Path(work).resolve(strict=True)
        # Cargo may hard-link release binaries. The SDK accepts only single-link files.
        payload = shutil.copyfile(binary, staging / binary.name)
        built = json.loads(output(*cli, "pack", "manifest.json", payload, package))
    digest = sha256(package.read_bytes()).hexdigest()
    inspected = json.loads(output(*cli, "inspect", package))
    require(built == inspected and inspected["manifest"] == manifest and inspected["sha256"] == digest,
            "packaged manifest or digest mismatch")


def distribute(manifest, out, notices_only):
    rust = output("rustc", "-vV").splitlines()
    require("release: 1.96.0" in rust, "use Rust 1.96.0")
    target = next(line.removeprefix("host: ") for line in rust if line.startswith("host: "))
    prefix = f"live-voice-{manifest['version']}-{target}"
    out.mkdir(parents=True, exist_ok=True)
    license_file = out / (prefix + ".LICENSE.txt")
    notices = out / (prefix + ".THIRD-PARTY.txt")
    standard_library = out / (prefix + ".COPYRIGHT-library.html")
    package = out / (prefix + ".pcsp")
    assets = [license_file, notices]
    if not notices_only:
        assets.extend([standard_library, package])
    for asset in assets:
        for path in (asset, out / (asset.name + ".sha256")):
            require(not path.exists() and not path.is_symlink(), "use a fresh output directory")
    binary, third_party = build(ROOT, target)
    documents = {license_file: (ROOT / "LICENSE").read_bytes(), notices: third_party}
    if not notices_only:
        sysroot = Path(output("rustc", "--print", "sysroot"))
        documents[standard_library] = (sysroot / "share/doc/rust/COPYRIGHT-library.html").read_bytes()
        pack(manifest, package, binary)
    for asset, data in documents.items():
        with asset.open("xb") as handle:
            handle.write(data)
    for asset in assets:
        digest = sha256(asset.read_bytes()).hexdigest()
        with (out / (asset.name + ".sha256")).open("xb") as handle:
            handle.write(f"{digest}  {asset.name}\n".encode("ascii"))
        print(f"{asset}  {digest}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tag", help="verify an annotated version tag against HEAD")
    destination = parser.add_mutually_exclusive_group()
    destination.add_argument("--out", type=Path, help="build and package the native binary with license notices")
    destination.add_argument("--notices-out", type=Path, help="build and emit only license notices for bundling")
    args = parser.parse_args()
    checked = check(args.tag)
    if args.out or args.notices_out:
        distribute(checked, (args.out or args.notices_out).resolve(), args.notices_out is not None)

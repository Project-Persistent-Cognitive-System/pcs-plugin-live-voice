"""Collect the upstream notices for one native Cargo release build."""
import json
from pathlib import Path
import re
import subprocess


DOCUMENT = re.compile(r"(?:LICEN[CS]E|COPYING|COPYRIGHT|NOTICE)(?:[-.][\w.-]+)?", re.I)


def ring_credits(root, files):
    # ring's top-level LICENSE refers to per-file ISC notices. Retain the
    # individual credits alongside the common terms in LICENSE-other-bits.
    required = {"LICENSE-BoringSSL", "LICENSE-other-bits", "third_party/fiat/LICENSE",
                "src/polyfill/once_cell/LICENSE-APACHE", "src/polyfill/once_cell/LICENSE-MIT"}
    if not required.issubset(files):
        raise SystemExit("review ring's nested licensing before distributing this version")
    terms = files["LICENSE-other-bits"].partition("\n\n")[2].strip()
    if not terms.startswith("Permission to use, copy, modify"):
        raise SystemExit("review ring's ISC license text")
    credits = set()
    for source in root.rglob("*"):
        if source.suffix not in {".rs", ".h", ".c", ".inl"} or not source.is_file():
            continue
        with source.open("rb") as handle:
            prefix = handle.read(4096).decode("utf-8", "ignore")
        header = "\n".join(line.strip(" /*") for line in prefix.splitlines())
        if "Permission to use, copy, modify" in header:
            authors, found, _ = header.partition(terms)
            if not found or "Copyright" not in authors:
                raise SystemExit(f"review ISC terms in ring/{source.relative_to(root)}")
            credits.update(line for line in authors.splitlines() if "Copyright" in line)
    if not credits:
        raise SystemExit("no ring ISC source credits found")
    return "\n".join(sorted(credits)) + "\n\n" + terms


def documents(pkg):
    root = Path(pkg["manifest_path"]).parent
    files = {}
    for path in root.rglob("*"):
        if not DOCUMENT.fullmatch(path.name) or not path.is_file():
            continue
        if not path.resolve(strict=True).is_relative_to(root.resolve(strict=True)):
            raise SystemExit(f"license outside crate: {pkg['name']}")
        files[path.relative_to(root).as_posix()] = path.read_text("utf-8").rstrip()
    if not files or not all(files.values()) or not pkg["license"]:
        raise SystemExit(f"missing license text or declaration: {pkg['name']} {pkg['version']}")
    if pkg["name"] == "ring":
        files["ISC source headers"] = ring_credits(root, files)
    return files


def build(root, target):
    # The lockfile also contains test-only and foreign-target dependencies.
    # Cargo emits compiler-artifact for cached crates as well as fresh builds.
    stream = subprocess.check_output(
        ["cargo", "build", "--offline", "--locked", "--release", "--message-format=json-render-diagnostics"],
        cwd=root)
    artifacts = [msg for msg in map(json.loads, stream.splitlines()) if msg["reason"] == "compiler-artifact"]
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--offline", "--locked", "--format-version", "1", "--filter-platform", target],
        cwd=root))
    packages = {p["id"]: p for p in metadata["packages"]}
    root_id = metadata["resolve"]["root"]
    binary, = [Path(a["executable"]) for a in artifacts if a["package_id"] == root_id and a["executable"]]
    active = [packages[key] for key in {a["package_id"] for a in artifacts}]
    lines = [f"Live Voice {packages[root_id]['version']} | {target}",
             "Cargo release dependencies, including build tools and procedural macros.",
             "First-party PCS components are covered by the adjacent Apache-2.0 license.",
             "Upstream terms are reproduced below. Identical texts are grouped by source.", ""]
    texts = {}
    for pkg in sorted(active, key=lambda p: (p["name"], p["version"])):
        name = pkg["name"]
        label = f"{name} {pkg['version']}"
        if pkg["source"] is None:
            from_sdk = Path(pkg["manifest_path"]).parent == root / "sdk/crates" / name
            if (pkg["id"] != root_id and not from_sdk) or pkg["license"] != "Apache-2.0":
                raise SystemExit(f"review local dependency: {name}")
            lines.append(f"{label} | Apache-2.0 (PCS)")
            continue
        lines.append(f"{label} | {pkg['license']}")
        if name == "webpki-roots":
            lines.append("  Mozilla trust anchors (CDLA-Permissive-2.0)")
        for path, body in sorted(documents(pkg).items()):
            texts.setdefault(body, []).append(f"{label} / {path}")
    if not texts:
        raise SystemExit("no third-party notices collected")
    for body, sources in texts.items():
        lines.extend(["", "=" * 72, *sources, "", body])
    return binary, ("\n".join(lines) + "\n").encode("utf-8")

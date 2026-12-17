"""Independently check a native bundle against Cargo's normal and build dependency tree."""
from hashlib import sha256
from pathlib import Path
import subprocess
import sys


def verify(directory):
    package, = directory.glob("*.pcsp")
    license_file = package.with_suffix(".LICENSE.txt")
    notices = package.with_suffix(".THIRD-PARTY.txt")
    standard_library = package.with_suffix(".COPYRIGHT-library.html")
    if license_file.read_bytes() != Path("LICENSE").read_bytes():
        raise SystemExit("Apache license differs from the repository")
    sysroot = Path(subprocess.check_output(["rustc", "--print", "sysroot"], encoding="utf-8").strip())
    if standard_library.read_bytes() != (sysroot / "share/doc/rust/COPYRIGHT-library.html").read_bytes():
        raise SystemExit("Rust standard library notices differ from the toolchain")
    for asset in (package, license_file, notices, standard_library):
        digest = sha256(asset.read_bytes()).hexdigest()
        if (directory / (asset.name + ".sha256")).read_bytes() != f"{digest}  {asset.name}\n".encode():
            raise SystemExit(f"incorrect checksum for {asset.name}")
    report = notices.read_text("utf-8")
    tree = subprocess.check_output(
        ["cargo", "tree", "--offline", "--locked", "-e", "normal,build", "--prefix", "none", "--format", "{p}"],
        encoding="utf-8")
    for line in tree.splitlines():
        name, version = line.split()[:2]
        if f"\n{name} {version.removeprefix('v')} | " not in report:
            raise SystemExit(f"missing dependency: {name} {version}")
    for marker in ("LICENSE-BoringSSL", "third_party/fiat/LICENSE", "src/polyfill/once_cell/LICENSE-MIT",
                   "ISC source headers", "Intel Corporation.", "LICENSE-UNICODE",
                   "Community Data License Agreement - Permissive - Version 2.0"):
        if marker not in report:
            raise SystemExit(f"review missing upstream notice: {marker}")


if __name__ == "__main__":
    verify(Path(sys.argv[1]))

"""Compile the examples in docs/CRATES.md without workspace feature unification."""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]


def cargo(*args, cwd=ROOT):
    return subprocess.check_output(["cargo", *args], cwd=cwd, text=True)


def project(path, package, feature, source):
    options = "" if feature == "default" else f', default-features = false, features = ["{feature}"]'
    (path / "Cargo.toml").write_text(
        '[workspace]\n[package]\nname = "consumer"\nversion = "0.0.0"\nedition = "2024"\n'
        f'[dependencies]\nsdk = {{ package = "{package.name}", path = {json.dumps(str(package))}{options} }}\n'
    )
    shutil.copyfile(ROOT / "Cargo.lock", path / "Cargo.lock")
    (path / "src").mkdir()
    (path / "src/main.rs").write_text(source + "\n")


def main():
    metadata = json.loads(cargo("metadata", "--format-version", "1", "--locked", "--no-deps"))
    packages = {
        p["name"]: Path(p["manifest_path"]).parent
        for p in metadata["packages"] if p["publish"] != []
    }
    os.environ.setdefault("CARGO_TARGET_DIR", metadata["target_directory"])
    rows = re.findall(
        r"^\| (turbomcp[\w-]*) \| ([\w-]+) \| `([^`]+)` \|$",
        (ROOT / "docs/CRATES.md").read_text(), re.MULTILINE,
    )
    roles = {"client", "proxy"} | {
        feature for package in metadata["packages"] if package["name"] == "turbomcp"
        for feature in package["features"] if feature.startswith("ext-")
    }
    actual = {feature for name, feature, _ in rows if name == "turbomcp"}
    if roles != actual:
        raise SystemExit(f"Facade role mismatch: {roles ^ actual}")
    covered = {name for name, _, _ in rows} | {"turbomcp-cli", "turbomcp-macros"}
    if covered != packages.keys():
        raise SystemExit(f"Consumer inventory mismatch: {covered ^ packages.keys()}")
    for name, feature, expression in rows:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)
            project(path, packages[name], feature, f"fn main() {{ let _ = {expression}; }}")
            cargo("check", "--quiet", cwd=path)
            tree = cargo("tree", "--locked", "-e", "normal", "--prefix", "none",
                         "--format", "{p}", cwd=path)
            count = len({line.removesuffix(" (*)") for line in tree.splitlines()}) - 2
            print(f"{name} ({feature})   {count} dependencies", flush=True)
    # Verify the diagnostic in a real consumer that depends on the macros alone.
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory)
        project(path, packages["turbomcp-macros"], "default",
                "#[derive(Clone)] struct Demo;\n#[sdk::server] impl Demo {}\nfn main() {}")
        result = subprocess.run(["cargo", "check", "--quiet"], cwd=path, text=True, capture_output=True)
        if result.returncode == 0 or "add `turbomcp`" not in result.stderr:
            raise SystemExit(f"Expected missing facade diagnostic. Cargo reported {result.stderr}")
    cargo("check", "--locked", "--quiet", cwd=packages["turbomcp"] / "tests/renamed_dependency")
    cargo("run", "--locked", "--quiet", "-p", "turbomcp-cli", "--", "--help")


if __name__ == "__main__":
    main()

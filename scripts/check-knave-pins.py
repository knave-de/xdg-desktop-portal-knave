"""Check that the coordinated Knave dependencies resolve to one release tag."""
import re
import tomllib
from pathlib import Path

root = Path(__file__).resolve().parents[1]
deps = tomllib.loads((root / "Cargo.toml").read_text())["dependencies"]
packages = tomllib.loads((root / "Cargo.lock").read_text())["package"]
# The palette library is published on crates.io and has its own release cycle.
names = {name for name in deps if name.startswith("knave-") and name != "knave-ui"}
tag = deps["knave-desktop-api"].get("tag", "")
if not re.fullmatch(r"v\d+\.\d+\.\d+", tag):
    raise SystemExit("Knave dependencies require an immutable vX.Y.Z Git tag")
url = "https://github.com/knave-de/knave.git"
commits = set()
for name in sorted(names):
    sources = [p.get("source") for p in packages if p["name"] == name]
    match = re.fullmatch(
        rf"git\+{re.escape(url)}\?tag={re.escape(tag)}#([0-9a-f]{{40}})",
        sources[0] if len(sources) == 1 else "",
    )
    if (deps[name].get("git") != url or deps[name].get("tag") != tag
            or "rev" in deps[name] or "branch" in deps[name] or not match):
        raise SystemExit(f"{name} must use the coordinated tag {tag}")
    commits.add(match.group(1))
if len(commits) != 1:
    raise SystemExit(f"Knave dependencies resolve to multiple commits: {sorted(commits)}")

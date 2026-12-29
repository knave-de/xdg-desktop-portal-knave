"""Check that the coordinated Knave dependencies resolve to one immutable revision."""
import re
import tomllib
from pathlib import Path

root = Path(__file__).resolve().parents[1]
deps = tomllib.loads((root / "Cargo.toml").read_text())["dependencies"]
packages = tomllib.loads((root / "Cargo.lock").read_text())["package"]
# The palette library is published on crates.io and has its own release cycle.
names = {name for name in deps if name.startswith("knave-") and name != "knave-ui"}
pin = deps["knave-desktop-api"]
kind = "rev" if "rev" in pin else "tag"
value = pin.get(kind, "")
pattern = r"[0-9a-f]{40}" if kind == "rev" else r"v\d+\.\d+\.\d+"
if not re.fullmatch(pattern, value):
    raise SystemExit("Knave dependencies require a full commit SHA or vX.Y.Z Git tag")

url = "https://github.com/knave-de/knave.git"
commits = set()
for name in sorted(names):
    sources = [p.get("source") for p in packages if p["name"] == name]
    match = re.fullmatch(
        rf"git\+{re.escape(url)}\?{kind}={re.escape(value)}#([0-9a-f]{{40}})",
        sources[0] if len(sources) == 1 else "",
    )
    dep = deps[name]
    if (dep.get("git") != url or dep.get(kind) != value
            or any(key in dep for key in {"tag", "rev", "branch"} - {kind})
            or not match or (kind == "rev" and match.group(1) != value)):
        raise SystemExit(f"{name} must use the coordinated {kind} {value}")
    commits.add(match.group(1))
if len(commits) != 1:
    raise SystemExit(f"Knave dependencies resolve to multiple commits: {sorted(commits)}")

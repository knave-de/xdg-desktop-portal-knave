"""Check that the coordinated Knave dependencies resolve to one exact commit."""
import re
import tomllib
from pathlib import Path

root = Path(__file__).resolve().parents[1]
deps = tomllib.loads((root / "Cargo.toml").read_text())["dependencies"]
packages = tomllib.loads((root / "Cargo.lock").read_text())["package"]
names = {name for name in deps if name.startswith("knave-")}
revision = deps["knave-desktop-api"]["rev"]
if not re.fullmatch("[0-9a-f]{40}", revision):
    raise SystemExit("Knave dependencies require a full Git commit")
url = "https://github.com/knave-de/knave.git"
for name in sorted(names):
    sources = [p.get("source") for p in packages if p["name"] == name]
    if (deps[name].get("git") != url or deps[name].get("rev") != revision
            or sources != [f"git+{url}?rev={revision}#{revision}"]):
        raise SystemExit(f"{name} must use the coordinated revision {revision}")

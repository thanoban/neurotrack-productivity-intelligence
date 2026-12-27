"""Writes THIRD_PARTY_LICENSES.txt from the libraries built into the program.
Run it again after changing Cargo.toml: python npm/licenses.py"""
import json, pathlib, re, subprocess, sys

root = pathlib.Path(__file__).resolve().parent.parent
target = "x86_64-pc-windows-msvc"
run = lambda *a: subprocess.run(["cargo", *a], cwd=root, capture_output=True, check=True, encoding="utf8").stdout
used = {tuple(l.split()[:2]) for l in run("tree", "--target", target, "-e", "normal", "--prefix", "none").splitlines() if l.strip()}
# SQLCipher is compiled in, but Cargo lists it as a build tool.
used |= {tuple(l.split()[:2]) for l in run("tree", "--target", target, "-e", "normal,build", "--prefix", "none").splitlines() if l.startswith("sqlcipher-src ")}
pkgs = [p for p in json.loads(run("metadata", "--format-version", "1", "--filter-platform", target))["packages"]
        if (p["name"], "v" + p["version"]) in used and p["source"]]
texts, missing = {}, []
for p in sorted(pkgs, key=lambda p: p["name"]):
    name = f"{p['name']} {p['version']} ({p['license']})"
    folder = pathlib.Path(p["manifest_path"]).parent
    files = [f for f in [*sorted(folder.iterdir()), *sorted(folder.glob("sqlcipher/*"))] if f.is_file() and re.match(r"(licen[sc]e|copying|notice|unlicense|copyright)", f.name, re.I)]
    if not files:
        missing.append(f"{name}  {p['repository'] or ''}")
    for f in files:
        t = "\n".join(l.rstrip() for l in f.read_text(encoding="utf8", errors="replace").strip().splitlines())
        texts.setdefault(t, []).append(name)
out = ["NeuroTrack includes the libraries below. Each keeps its own licence.\n"
       "SQLite, also included, is in the public domain: https://sqlite.org/copyright.html\n"]
if missing:
    out.append("These libraries name their licence but ship no licence text of their own:\n\n" + "\n".join(missing) + "\n")
for t, names in texts.items():
    out.append("=" * 78 + "\n" + "\n".join(dict.fromkeys(names)) + "\n" + "-" * 78 + "\n\n" + t + "\n")
(root / "THIRD_PARTY_LICENSES.txt").write_text("\n".join(out), encoding="utf8", newline="\n")
print(len(pkgs), "libraries,", len(texts), "texts, without own text:", missing, file=sys.stderr)

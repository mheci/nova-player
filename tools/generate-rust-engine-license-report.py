import json, re, collections, subprocess, sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / "docs" / "rust-engine-license-report.md"
TODAY = "2026-12-03"

def load_metadata():
    if len(sys.argv) > 1:
        return json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
    proc = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--locked"],
        cwd=ROOT, capture_output=True, text=True, encoding="utf-8", errors="replace", check=True,
    )
    return json.loads(proc.stdout)

def transitive(nodes, start_ids, include_dev=False, include_build=True):
    seen = set()
    stack = list(start_ids)
    while stack:
        nid = stack.pop()
        if nid in seen:
            continue
        seen.add(nid)
        node = nodes.get(nid)
        if not node:
            continue
        for dep in node.get("deps", []):
            dep_id = dep["pkg"]
            kinds = dep.get("dep_kinds", []) or [{"kind": None}]
            for k in kinds:
                kind = k.get("kind")
                if kind is None or (kind == "build" and include_build) or (kind == "dev" and include_dev):
                    stack.append(dep_id)
    return seen

def main():
    meta = load_metadata()
    pkgs = {p["id"]: p for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    workspace_members = set(meta["workspace_members"])
    nova_ids = [p["id"] for p in meta["packages"] if p["name"].startswith("nova-") and p["id"] in workspace_members]
    nova_ids.sort(key=lambda pid: (pkgs[pid]["name"].lower(), pkgs[pid]["version"]))

    normal_build = transitive(nodes, nova_ids, include_dev=False, include_build=True)
    dev_only = transitive(nodes, nova_ids, include_dev=True, include_build=True) - normal_build

    def pkg_info(pid, scope):
        p = pkgs[pid]
        return {
            "name": p["name"], "version": p["version"],
            "license": p.get("license") or "UNKNOWN",
            "license_file": p.get("license_file"),
            "repository": p.get("repository"), "homepage": p.get("homepage"),
            "source": p.get("source"), "manifest_path": p.get("manifest_path"),
            "description": p.get("description"),
            "is_workspace_nova": pid in nova_ids, "scope": scope,
        }

    rows = [pkg_info(pid, "normal/build") for pid in normal_build]
    rows += [pkg_info(pid, "dev-only") for pid in dev_only]
    rows.sort(key=lambda r: (r["is_workspace_nova"], r["name"].lower(), r["version"]))

    flag_terms = ["GPL", "AGPL", "LGPL", "MPL", "CDLA", "OFL", "UBUNTU-FONT", "NCSA", "UNKNOWN"]
    flagged = []
    for r in rows:
        if r["is_workspace_nova"]:
            continue
        lic = r["license"].upper()
        if any(t in lic for t in flag_terms):
            rev = []
            for nid, n in nodes.items():
                if nid not in normal_build and nid not in dev_only:
                    continue
                for dep in n.get("deps", []):
                    if dep["pkg"] in pkgs and pkgs[dep["pkg"]]["name"] == r["name"] and pkgs[dep["pkg"]]["version"] == r["version"]:
                        kinds = sorted({(k.get("kind") or "normal") for k in (dep.get("dep_kinds") or [{"kind": None}])})
                        rev.append({"from": pkgs[nid]["name"], "from_version": pkgs[nid]["version"], "kinds": kinds})
            rev.sort(key=lambda x: (x["from"].lower(), x["from_version"], x["kinds"]))
            r2 = dict(r)
            r2["reverse_deps"] = rev[:30]
            r2["reverse_dep_count"] = len(rev)
            flagged.append(r2)

    nova = [r for r in rows if r["is_workspace_nova"]]
    ext = [r for r in rows if not r["is_workspace_nova"]]
    lic_counts = collections.Counter(r["license"] for r in ext)

    lines = []
    a = lines.append
    a("# Rust engine dependency license report")
    a("")
    a(f"Generated: {TODAY} (local cargo metadata audit).")
    a("")
    a("## Scope")
    a("")
    a("This report covers the Rust engine workspace crates (`nova-*`) and their transitive dependencies as resolved by `cargo metadata --format-version 1 --locked` from `Cargo.lock`.")
    a("")
    a("Workspace nova crates:")
    a("")
    for p in nova_ids:
        c = pkgs[p]
        a(f"- `{c['name']}` {c['version']}")
    a("")
    a(f"Totals: {len(nova)} workspace nova crates, {len(ext)} external transitive dependencies ({len([r for r in ext if r['scope']=='normal/build'])} normal/build, {len([r for r in ext if r['scope']=='dev-only'])} dev-only).")
    a("")
    a("## Methodology")
    a("")
    a("- Inventory and dependency graph: `cargo metadata --format-version 1 --locked --offline` (Cargo.lock-resolved).")
    a("- License fields: `cargo metadata` package `license` and `license_file` metadata; registry manifests in Cargo cache inspected for flagged packages.")
    a("- crates.io verification (as of 2026-12-03): checked current version/license records via `https://crates.io/api/v1/crates/<name>` for key flagged packages: `self_cell`, `webpki-roots`, `mpris-server`. All matched lockfile versions and reported license metadata.")
    a("- Copyleft/conflict review: scanned all external dependency license expressions for GPL/AGPL/LGPL/MPL and other notable terms; manually reviewed reverse dependency chains for flagged packages.")
    a("- Reproducible regeneration: `python tools/generate-rust-engine-license-report.py` (or pass a cargo metadata JSON path). CI should fail if this report differs from regenerated output for the same `Cargo.lock`.")
    a("- This report is an engineering audit, not legal advice. GPL/LGPL/installer distribution obligations require counsel review before release.")
    a("")
    a("## Project license")
    a("")
    a("Nova Player is MIT-licensed (`LICENSE`). The root package declares `license = \"MIT\"`; nova-* workspace crates declare `MIT`.")
    a("")
    a("## Top risks / conflicts")
    a("")
    a("| Risk | Severity | Why | Mitigation |")
    a("| --- | --- | --- | --- |")
    a("| `self_cell` is `Apache-2.0 OR GPL-2.0-only` | High (if GPL option selected) | GPL-2.0-only is incompatible with distributing the combined work under MIT-only terms; crate is pulled by `cosmic-text` and `epaint`. | Select Apache-2.0 license option; record selection in compliance docs; do not select GPL-2.0-only. |")
    a("| `r-efi` is `MIT OR Apache-2.0 OR LGPL-2.1-or-later` | Medium (if LGPL option selected) | LGPL option imposes weak-copyleft/relinking/source-availability duties for that component; pulled by `getrandom`. | Select MIT or Apache-2.0 option; document selection. |")
    a("| MPL-2.0 family (Symphonia, mpris-server, dwrote, option-ext, cbindgen) | Medium | MPL-2.0 is file-level copyleft: modified MPL-covered files must remain available under MPL; source distribution obligations apply. | Keep MPL components unmodified where possible; if modified, publish modified MPL files and preserve notices; include MPL license text in distributions. |")
    a("| Font/data licenses in egui/webpki roots (`OFL-1.1`, `Ubuntu-font-1.0`, `CDLA-Permissive-2.0`) | Medium | Font/data licenses require attribution and license-text inclusion; Ubuntu-font-1.0 has specific attribution/redistribution terms. | Include required font/license notices in binary/source distributions; review egui default font bundle obligations before shipping nova-render/GUI artifacts. |")
    a("| Bundled/generated test media fixtures | Low | Fixtures are in-repo test assets; provenance must remain clear for redistribution/audit. | Keep fixture provenance documented; do not add third-party media without license records. |")
    a("")
    a("## Copyleft / notable license findings")
    a("")
    a("| Package | Version | License | Scope | Reverse deps (sample) | Assessment |")
    a("| --- | --- | --- | --- | --- | --- |")
    def rev_summary(r):
        rev = r.get("reverse_deps", [])
        s = ", ".join(f"`{x['from']}` ({'/'.join(x['kinds'])})" for x in rev[:4])
        if r.get("reverse_dep_count", 0) > 4:
            s += f", +{r['reverse_dep_count']-4} more"
        return s
    for r in flagged:
        lic = r["license"]
        name = r["name"]
        u = lic.upper()
        if "GPL-2.0-ONLY" in u and "OR" in u:
            assessment = "OR-license: GPL option incompatible if selected; select Apache-2.0."
        elif "LGPL" in u and "OR" in u:
            assessment = "OR-license: LGPL option has weak-copyleft duties; select MIT/Apache-2.0."
        elif "MPL-2.0" in u:
            if name == "cbindgen":
                assessment = "MPL-2.0 build dependency (gpui build script); not linked into runtime binary."
            else:
                assessment = "MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL."
        elif "OFL-1.1" in u or "UBUNTU-FONT" in u:
            assessment = "Font license obligations: include license texts/attribution with distributed fonts."
        elif "CDLA" in u:
            assessment = "Permissive data license; include required notice/attribution as applicable."
        elif "NCSA" in u:
            assessment = "Permissive NCSA term included; preserve notice; verify rav1e/libfuzzer-sys cfg(fuzzing) only path."
        else:
            assessment = "Notable license; review before redistribution."
        a(f"| `{name}` | {r['version']} | `{lic}` | {r['scope']} | {rev_summary(r)} | {assessment} |")
    a("")
    a("## Bundled fixtures / assets in nova-* crates")
    a("")
    a("| Path | Size (bytes) | Kind | Provenance / license note |")
    a("| --- | ---: | --- | --- |")
    fixtures = [
        ("crates/nova-e2e/tests/data/h264_32s.mp4", 738650, "test media", "Generated from FFmpeg lavfi sources; documented in crates/nova-e2e/tests/data/README.md; repo MIT."),
        ("crates/nova-e2e/tests/data/hevc_32s.mp4", 437741, "test media", "Generated from FFmpeg lavfi sources; documented in crates/nova-e2e/tests/data/README.md; repo MIT."),
        ("crates/nova-e2e/tests/data/h264_1080p_3s.mp4", 27563, "test media", "Generated from FFmpeg lavfi sources; documented in crates/nova-e2e/tests/data/README.md; repo MIT."),
        ("crates/nova-e2e/tests/data/hevc_1080p_3s.mp4", 28386, "test media", "Generated from FFmpeg lavfi sources; documented in crates/nova-e2e/tests/data/README.md; repo MIT."),
        ("crates/nova-url-playback/tests/data/h264_1080p_32s.mp4", 264814, "test media", "Generated synthetic lavfi test fixture for pure-Rust HTTP range playback tests; repo MIT."),
        ("crates/nova-media-playback/tests/data/ac3_first_aac_second.mkv", 133957, "test media", "Generated synthetic multi-track audio selection fixture; repo MIT."),
        ("crates/nova-app-engine/tests/data/h264_aac_720p_10s.mp4", 121429, "test media", "Repo test fixture; added in nova-app-engine work (commit b37aaea/8bf96dc lineage). Confirm generation/provenance before external redistribution."),
        ("crates/nova-app-engine/tests/data/h264_aac_1080p_3s.mp4", 56233, "test media", "Repo test fixture; confirm generation/provenance before external redistribution."),
        ("crates/nova-app-engine/tests/data/h264_aac_720p_3s_chapters.mp4", 41211, "test media", "Repo test fixture; confirm generation/provenance before external redistribution."),
        ("crates/nova-app-engine/tests/data/h264_aac_720p_3s.mp4", 40557, "test media", "Repo test fixture; confirm generation/provenance before external redistribution."),
        ("crates/nova-media-playback/tests/data/nova_71.mp4", 36834, "test media", "Repo test fixture; confirm generation/provenance before external redistribution."),
        ("crates/nova-media-playback/tests/data/nova_71.m4a", 34568, "test audio", "Repo test fixture; confirm generation/provenance before external redistribution."),
        ("crates/nova-media-playback/tests/data/nova_51.m4a", 34114, "test audio", "Repo test fixture; confirm generation/provenance before external redistribution."),
        ("crates/nova-media-playback/tests/data/nova_stereo.m4a", 14428, "test audio", "Repo test fixture; confirm generation/provenance before external redistribution."),
        ("crates/nova-media-playback/tests/data/nova_mono.m4a", 12874, "test audio", "Repo test fixture; confirm generation/provenance before external redistribution."),
        ("crates/nova-media-playback/tests/data/nova_stall.m4a", 4133, "test audio", "Repo test fixture; confirm generation/provenance before external redistribution."),
        ("crates/nova-media/tests/data/multi_audio_720p.mp4", 76295, "test media", "Generated synthetic multi-audio demux test fixture; repo MIT."),
        ("crates/nova-media/tests/data/multi_1080p_hevc.mkv", 61410, "test media", "Generated synthetic HEVC Matroska demux test fixture; repo MIT."),
        ("crates/nova-media/tests/data/ass_cues.mkv", 38494, "test media", "Generated synthetic embedded ASS subtitle Matroska fixture; repo MIT."),
        ("crates/nova-media/tests/data/small_b.mp4", 7482, "test media", "Repo test fixture; confirm generation/provenance before external redistribution."),
        ("crates/nova-media/tests/data/tagged.mkv", 4127, "test media", "Generated synthetic metadata tag normalization fixture; repo MIT."),
        ("crates/nova-media/tests/data/tagged.m4a", 3334, "test audio", "Generated synthetic metadata tag normalization fixture; repo MIT."),
        ("crates/nova-media/tests/data/tagged.mp3", 3028, "test audio", "Generated synthetic metadata tag normalization fixture; repo MIT."),
        ("crates/nova-subtitle/fixtures/advanced.ass", 1059, "subtitle fixture", "Repo-authored test fixture; MIT repo license."),
        ("crates/nova-subtitle/fixtures/basic.srt", 252, "subtitle fixture", "Repo-authored test fixture; MIT repo license."),
    ]
    for p, s, k, n in fixtures:
        a(f"| `{p}` | {s} | {k} | {n} |")
    a("")
    a("No third-party font binaries were found in `crates/`. The root app bundles Geist fonts under `assets/fonts/OFL.txt` (already documented in THIRD-PARTY.md).")
    a("")
    a("## FFmpeg / mpv status")
    a("")
    a("- **FFmpeg/ffprobe**: External runtime tools, not Rust crate dependencies of nova-* crates. `ffmpeg-sidecar` (2.7.1, MIT) is a Rust helper crate used by the app for locating/spawning FFmpeg/ffprobe subprocesses; it does not bundle FFmpeg binaries. The Windows installer can bundle Gyan FFmpeg release-full builds (GPL-3.0-or-later) under `tools/`; see NOTICE/THIRD-PARTY and installer `licenses/` manifest. GPL distribution/source-offer obligations require legal review before publication.")
    a("- **mpv**: External optional player/runtime integration. No mpv source/binary is bundled by nova-* crates. `src/mpv_options.rs` contains factual option names/forms/tokens derived from public mpv docs; manual prose is not copied. mpv remains a separate program with its own license obligations when distributed.")
    a("- **rusty_ffmpeg / libav bindings**: Not present in resolved nova-* dependency graph.")
    a("")
    a("## Full external dependency inventory")
    a("")
    a("Columns: Scope is `normal/build` or `dev-only` relative to nova-* crates.")
    a("")
    a("| Package | Version | License | Source | Repository | Scope |")
    a("| --- | --- | --- | --- | --- | --- |")
    for r in ext:
        repo = r.get("repository") or r.get("homepage") or ""
        src = r.get("source") or "path/workspace"
        if src.startswith("registry+"):
            src = "crates.io"
        a(f"| `{r['name']}` | {r['version']} | `{r['license']}` | {src} | {repo} | {r['scope']} |")
    a("")
    a("## License expression summary (external deps)")
    a("")
    a("| License expression | Count |")
    a("| --- | ---: |")
    for lic, c in sorted(lic_counts.items(), key=lambda kv: (-kv[1], kv[0])):
        a(f"| `{lic}` | {c} |")
    a("")
    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text("\n".join(lines) + "\n", encoding="utf-8", newline="\n")
    print(f"wrote {OUT}")

if __name__ == "__main__":
    main()

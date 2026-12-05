#!/usr/bin/env python3
"""Detection-eval fixture pack generator (P2-026, E2.3).

Renders the committed template pack's templates over varied synthetic
backgrounds into a fixture pack with ground-truth boxes and a sha
table — the synthetic eval set P2-027 (calibration) and P2-030
(golden tests: IoU >= 0.8 per badge fixture, zero FP on clean
fixtures) consume. Every fixture is synthesized in-house: the
templates come from the committed `templates/prod/` pack (P0-094,
never re-rendered here), the backgrounds are drawn by this script
(no photos, no scraped assets, no brand marks).

What this is NOT: a precision/recall claim. The fixtures prove the
matcher can find the pack's own templates at known positions over
known backgrounds; real-image performance needs the P2-030 golden
set's judgement, not this pack's.

Fixture set (68 PNGs, canvas 800x450, scale 1.0 only):
  - 8 prod templates x 4 backgrounds x 2 placements = 64 marked.
  - 4 clean controls (one per background, no template) for the
    zero-false-positive leg.
Scene-text pack (P2-037, E2.4): a second pack of 32 PNGs in
`detect-eval-scene/` — the 4 text templates x 4 backgrounds x 2
placements, rendered as SCENE text instead of overlay text: the
text is composited onto the background, then the scene acts on
it — a differently-seeded noise-blocks texture at 50% alpha over
the box, then a radius-1 blur of the box region — so the glyphs
are partly occluded by scene texture, their contrast drops, and
the background between glyphs is no longer uniform. The overlay
pack and the scene pack share the same template/background/
placement/box grid, so each scene fixture pairs 1:1 with an
overlay text fixture (`paired_overlay` in the scene manifest) —
the overlay-vs-scene classifier (P2-037) is evaluated on the
paired set: 32 overlay positives, 32 scene negatives.
Backgrounds (all deterministic, Pillow-only):
  flat-light (solid 200), flat-dark (solid 60),
  gradient-h (horizontal 40 -> 220), noise-blocks (16 px cells,
  seeded `random`, gray 40..220).
Placements: corner = bottom-right, 8 px margin (exercises the P2-025
position priors); centre = canvas centre. The manifest records the
ground-truth box {x, y, w, h} in canvas pixels at scale 1.0.

Pack integrity: each template PNG is verified against
`templates/prod/manifest.json` (sha256 + bytes) BEFORE compositing,
fail-closed — a fixture pack built from a tampered pack is refused,
and the fixtures prove the shipped pack, not a re-render.

Determinism: fixed seeds, Pillow rendering only, no timestamps in
PNG output. The template PNGs are loaded from disk (byte-stable);
the backgrounds are pure functions of their (name, seed).

Usage:
  eval_fixtures_gen.py [--out DIR] [--pack-dir DIR]
                                       generate the fixture pack
                                       (default <repo>/crates/engine/
                                       tests/fixtures/detect-eval,
                                       pack <repo>/templates/prod)
  eval_fixtures_gen.py --check [--out DIR] [--pack-dir DIR]
                                       regenerate to temp and compare:
                                       fixture bytes, manifest sha256/
                                       bytes/box fields, fixture set.
Exit 0 on success, 1 on failure. No network, no secrets, no spending.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import random
import sys
import tempfile
from pathlib import Path

from PIL import Image, ImageDraw, ImageFilter

GENERATOR_VERSION = 2
CANVAS_WIDTH = 800
CANVAS_HEIGHT = 450
MARGIN = 8
SCALE = 1.0
NOISE_SEED = 20261203
NOISE_CELL = 16
# Scene-text pack (P2-037): the texture the scene lays over the
# text — a DIFFERENT seed from the background noise, so the
# background between scene glyphs is genuinely non-uniform even
# on a noise-blocks background (same seed would leave bg pixels
# unchanged). Alpha 128 ~= 50% occlusion; blur radius 1 softens
# the glyph edges the way scene texture does.
SCENE_NOISE_SEED = NOISE_SEED + 7
SCENE_TEXTURE_ALPHA = 128
SCENE_BLUR_RADIUS = 1

# name, kind of background
BACKGROUNDS = ("flat-light", "flat-dark", "gradient-h", "noise-blocks")
PLACEMENTS = ("corner", "centre")


def repo_root() -> Path:
    return Path(__file__).resolve().parent.parent


def default_out() -> Path:
    return repo_root() / "crates" / "engine" / "tests" / "fixtures" / "detect-eval"


def default_scene_out() -> Path:
    return repo_root() / "crates" / "engine" / "tests" / "fixtures" / "detect-eval-scene"


def default_pack_dir() -> Path:
    return repo_root() / "templates" / "prod"


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def render_noise_blocks(seed: int, width: int = CANVAS_WIDTH, height: int = CANVAS_HEIGHT) -> Image.Image:
    """Deterministic noise-blocks texture, RGB, seeded `random`."""
    img = Image.new("RGB", (width, height))
    draw = ImageDraw.Draw(img)
    rng = random.Random(seed)
    for top in range(0, height, NOISE_CELL):
        for left in range(0, width, NOISE_CELL):
            v = rng.randint(40, 220)
            draw.rectangle(
                [left, top,
                 min(left + NOISE_CELL - 1, width - 1),
                 min(top + NOISE_CELL - 1, height - 1)],
                fill=(v, v, v),
            )
    return img


def render_background(name: str) -> Image.Image:
    """Deterministic synthetic background, RGB, canvas-sized."""
    width, height = CANVAS_WIDTH, CANVAS_HEIGHT
    if name == "flat-light":
        return Image.new("RGB", (width, height), (200, 200, 200))
    if name == "flat-dark":
        return Image.new("RGB", (width, height), (60, 60, 60))
    if name == "gradient-h":
        img = Image.new("RGB", (width, height))
        draw = ImageDraw.Draw(img)
        for x in range(width):
            v = 40 + (220 - 40) * x // (width - 1)
            draw.line([(x, 0), (x, height - 1)], fill=(v, v, v))
        return img
    if name == "noise-blocks":
        return render_noise_blocks(NOISE_SEED, width, height)
    raise ValueError(f"unknown background: {name!r}")


def placement_box(template_size: tuple[int, int], placement: str) -> tuple[int, int, int, int]:
    """Ground-truth box (x, y, w, h) for a template at a placement."""
    tw, th = template_size
    if placement == "corner":
        return (CANVAS_WIDTH - tw - MARGIN, CANVAS_HEIGHT - th - MARGIN, tw, th)
    if placement == "centre":
        return ((CANVAS_WIDTH - tw) // 2, (CANVAS_HEIGHT - th) // 2, tw, th)
    raise ValueError(f"unknown placement: {placement!r}")


def load_pack_templates(pack_dir: Path) -> list[dict]:
    """Load the committed pack: verify every PNG against the manifest
    (sha256 + bytes) first, fail-closed; return entries with images."""
    manifest_path = pack_dir / "manifest.json"
    if not manifest_path.exists():
        raise SystemExit(f"eval_fixtures_gen: missing pack manifest: {manifest_path}")
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    if manifest.get("source") != "synthesized":
        raise SystemExit(
            f"eval_fixtures_gen: pack {pack_dir} source is "
            f"{manifest.get('source')!r}, not 'synthesized' — refusing to "
            "build fixtures from a non-synthetic pack"
        )
    templates = []
    for entry in manifest["templates"]:
        path = pack_dir / entry["file"]
        if not path.exists():
            raise SystemExit(f"eval_fixtures_gen: missing template file: {path}")
        actual_sha = sha256_file(path)
        if entry.get("sha256") != actual_sha:
            raise SystemExit(
                f"eval_fixtures_gen: template checksum stale: {path} "
                f"(manifest {str(entry.get('sha256'))[:12]}… != file "
                f"{actual_sha[:12]}…) — run `just templates-gen` first"
            )
        if entry.get("bytes") != path.stat().st_size:
            raise SystemExit(f"eval_fixtures_gen: template bytes stale: {path}")
        img = Image.open(path)
        img.load()
        if img.mode != "RGBA":
            raise SystemExit(f"eval_fixtures_gen: template not RGBA: {path}")
        templates.append({**entry, "image": img})
    if not templates:
        raise SystemExit(f"eval_fixtures_gen: pack {pack_dir} has no templates")
    return templates


def composite(background: Image.Image, template: Image.Image, box: tuple[int, int, int, int]) -> Image.Image:
    """Alpha-composite the template onto the background at box (x, y)."""
    x, y, _, _ = box
    canvas = background.convert("RGBA")
    canvas.alpha_composite(template, (x, y))
    return canvas.convert("RGB")


def fixture_name(template_name: str, background: str, placement: str) -> str:
    return f"{template_name}-{background}-{placement}.png"


def scene_fixture_name(template_name: str, background: str, placement: str) -> str:
    return f"scene-{template_name}-{background}-{placement}.png"


def scenify(canvas: Image.Image, box: tuple[int, int, int, int]) -> Image.Image:
    """Turn overlay text inside `box` into scene text (P2-037):
    lay the differently-seeded noise texture over the box at 50%
    alpha, then blur the box region — the scene occludes the glyphs
    instead of the glyphs sitting on top of it. Returns a new RGB
    image; the input canvas is not modified."""
    x, y, w, h = box
    out = canvas.convert("RGB")
    region = out.crop((x, y, x + w, y + h)).convert("RGBA")
    texture = render_noise_blocks(SCENE_NOISE_SEED, w, h).convert("RGBA")
    texture.putalpha(SCENE_TEXTURE_ALPHA)
    region.alpha_composite(texture)
    region = region.filter(ImageFilter.GaussianBlur(SCENE_BLUR_RADIUS))
    out.paste(region.convert("RGB"), (x, y))
    return out


def generate_scene_pack(out_dir: Path, pack_dir: Path) -> dict:
    """Render the scene-text pack into out_dir; return its manifest.
    Same grid as the overlay pack but only the text templates, each
    fixture paired 1:1 with its overlay twin (`paired_overlay`)."""
    out_dir.mkdir(parents=True, exist_ok=True)
    templates = [t for t in load_pack_templates(pack_dir) if t["kind"] == "text"]
    pack_manifest = json.loads((pack_dir / "manifest.json").read_text(encoding="utf-8"))
    fixtures: list[dict] = []
    for background in BACKGROUNDS:
        bg = render_background(background)
        for entry in templates:
            img = entry["image"]
            for placement in PLACEMENTS:
                box = placement_box(img.size, placement)
                name = scene_fixture_name(entry["name"], background, placement)
                path = out_dir / name
                scenify(composite(bg, img, box), box).save(path, format="PNG", compress_level=6)
                x, y, w, h = box
                fixtures.append({
                    "name": name,
                    "file": name,
                    "sha256": sha256_file(path),
                    "bytes": path.stat().st_size,
                    "template": entry["name"],
                    "kind": "scene-text",
                    "background": background,
                    "placement": placement,
                    "scale": SCALE,
                    "box": {"x": x, "y": y, "w": w, "h": h},
                    "paired_overlay": fixture_name(entry["name"], background, placement),
                })
    manifest = {
        "generator": "scripts/eval_fixtures_gen.py",
        "generator_version": GENERATOR_VERSION,
        "source": "synthesized",
        "canvas": {"width": CANVAS_WIDTH, "height": CANVAS_HEIGHT},
        "pack": pack_manifest.get("pack"),
        "pack_version": pack_manifest.get("pack_version"),
        "detector_id": (
            f"template-pack-{pack_manifest.get('pack')}-"
            f"{pack_manifest.get('pack_version')}"
        ),
        "backgrounds": list(BACKGROUNDS),
        "placements": list(PLACEMENTS),
        "scale": SCALE,
        "fixtures": fixtures,
    }
    (out_dir / "manifest.json").write_text(
        json.dumps(manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    return manifest


def generate_pack(out_dir: Path, pack_dir: Path) -> dict:
    """Render the fixture pack into out_dir; return its manifest."""
    out_dir.mkdir(parents=True, exist_ok=True)
    templates = load_pack_templates(pack_dir)
    pack_manifest = json.loads((pack_dir / "manifest.json").read_text(encoding="utf-8"))
    fixtures: list[dict] = []
    clean: list[dict] = []
    for background in BACKGROUNDS:
        bg = render_background(background)
        clean_name = f"clean-{background}.png"
        clean_path = out_dir / clean_name
        bg.save(clean_path, format="PNG", compress_level=6)
        clean.append({
            "name": clean_name,
            "file": clean_name,
            "sha256": sha256_file(clean_path),
            "bytes": clean_path.stat().st_size,
            "background": background,
        })
        for entry in templates:
            img = entry["image"]
            for placement in PLACEMENTS:
                box = placement_box(img.size, placement)
                name = fixture_name(entry["name"], background, placement)
                path = out_dir / name
                composite(bg, img, box).save(path, format="PNG", compress_level=6)
                x, y, w, h = box
                fixtures.append({
                    "name": name,
                    "file": name,
                    "sha256": sha256_file(path),
                    "bytes": path.stat().st_size,
                    "template": entry["name"],
                    "kind": entry["kind"],
                    "background": background,
                    "placement": placement,
                    "scale": SCALE,
                    "box": {"x": x, "y": y, "w": w, "h": h},
                })
    manifest = {
        "generator": "scripts/eval_fixtures_gen.py",
        "generator_version": GENERATOR_VERSION,
        "source": "synthesized",
        "canvas": {"width": CANVAS_WIDTH, "height": CANVAS_HEIGHT},
        "pack": pack_manifest.get("pack"),
        "pack_version": pack_manifest.get("pack_version"),
        "detector_id": (
            f"template-pack-{pack_manifest.get('pack')}-"
            f"{pack_manifest.get('pack_version')}"
        ),
        "backgrounds": list(BACKGROUNDS),
        "placements": list(PLACEMENTS),
        "scale": SCALE,
        "fixtures": fixtures,
        "clean": clean,
    }
    (out_dir / "manifest.json").write_text(
        json.dumps(manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    return manifest


def generate(out: Path, pack_dir: Path) -> dict:
    return generate_pack(out, pack_dir)


def generate_all(out: Path, scene_out: Path, pack_dir: Path) -> tuple[dict, dict]:
    """Generate the overlay pack and the scene-text pack (P2-037)."""
    return generate(out, pack_dir), generate_scene_pack(scene_out, pack_dir)


def check_scene(out: Path, pack_dir: Path) -> int:
    """Check the scene-text pack the same way as `check` does the
    overlay pack: regenerate to temp and compare manifest, fixture
    set, bytes, sha256, and boxes."""
    failures: list[str] = []
    manifest_path = out / "manifest.json"
    if not manifest_path.exists():
        print(f"eval-fixtures-check: FAILED — missing scene manifest: {manifest_path}", file=sys.stderr)
        return 1
    committed = json.loads(manifest_path.read_text(encoding="utf-8"))
    with tempfile.TemporaryDirectory(prefix="eval-fixtures-scene-check-") as tmp:
        fresh_dir = Path(tmp) / "detect-eval-scene"
        try:
            fresh = generate_scene_pack(fresh_dir, pack_dir)
        except SystemExit as exc:
            print(f"eval-fixtures-check: FAILED — {exc}", file=sys.stderr)
            return 1
        fresh_manifest_text = (fresh_dir / "manifest.json").read_text(encoding="utf-8")
        if fresh_manifest_text != manifest_path.read_text(encoding="utf-8"):
            failures.append("scene manifest.json differs from a fresh regeneration")
        committed_names = {f["file"] for f in committed.get("fixtures", [])}
        fresh_names = {f["file"] for f in fresh.get("fixtures", [])}
        if committed_names != fresh_names:
            failures.append(
                f"scene fixture set differs from the generator "
                f"(missing={sorted(fresh_names - committed_names)}, "
                f"extra={sorted(committed_names - fresh_names)})"
            )
        for entry in committed.get("fixtures", []):
            path = out / entry["file"]
            if not path.exists():
                failures.append(f"missing scene fixture file: {entry['file']}")
                continue
            actual = sha256_file(path)
            if entry.get("sha256") != actual:
                failures.append(
                    f"scene manifest checksum stale: {entry['file']} "
                    f"(manifest {str(entry.get('sha256'))[:12]}… != file "
                    f"{actual[:12]}…)"
                )
            if entry.get("bytes") != path.stat().st_size:
                failures.append(f"scene manifest bytes stale: {entry['file']}")
            fresh_path = fresh_dir / entry["file"]
            if fresh_path.exists() and sha256_file(fresh_path) != actual:
                failures.append(
                    f"scene regen drift: {entry['file']} — run "
                    "`just eval-fixtures-gen` and commit"
                )
            box = entry.get("box", {})
            if not (
                0 <= box.get("x", -1)
                and 0 <= box.get("y", -1)
                and box.get("x", 0) + box.get("w", 0) <= CANVAS_WIDTH
                and box.get("y", 0) + box.get("h", 0) <= CANVAS_HEIGHT
            ):
                failures.append(f"scene box outside canvas: {entry['file']} {box}")
    if failures:
        print("eval-fixtures-check: FAILED (scene pack)", file=sys.stderr)
        for failure in failures:
            print(f"  - {failure}", file=sys.stderr)
        return 1
    print(
        f"eval-fixtures-check: OK — {len(committed.get('fixtures', []))} scene fixtures "
        "match the generator, manifest checksums + boxes verified"
    )
    return 0


def check(out: Path, pack_dir: Path) -> int:
    failures: list[str] = []
    manifest_path = out / "manifest.json"
    if not manifest_path.exists():
        print(f"eval-fixtures-check: FAILED — missing manifest: {manifest_path}", file=sys.stderr)
        return 1
    committed = json.loads(manifest_path.read_text(encoding="utf-8"))
    with tempfile.TemporaryDirectory(prefix="eval-fixtures-check-") as tmp:
        fresh_dir = Path(tmp) / "detect-eval"
        try:
            fresh = generate(fresh_dir, pack_dir)
        except SystemExit as exc:
            print(f"eval-fixtures-check: FAILED — {exc}", file=sys.stderr)
            return 1
        fresh_manifest_text = (fresh_dir / "manifest.json").read_text(encoding="utf-8")
        if fresh_manifest_text != manifest_path.read_text(encoding="utf-8"):
            failures.append("manifest.json differs from a fresh regeneration")
        committed_names = {f["file"] for f in committed.get("fixtures", [])}
        committed_names |= {c["file"] for c in committed.get("clean", [])}
        fresh_names = {f["file"] for f in fresh.get("fixtures", [])}
        fresh_names |= {c["file"] for c in fresh.get("clean", [])}
        if committed_names != fresh_names:
            failures.append(
                f"fixture set differs from the generator "
                f"(missing={sorted(fresh_names - committed_names)}, "
                f"extra={sorted(committed_names - fresh_names)})"
            )
        for entry in committed.get("fixtures", []) + committed.get("clean", []):
            path = out / entry["file"]
            if not path.exists():
                failures.append(f"missing fixture file: {entry['file']}")
                continue
            actual = sha256_file(path)
            if entry.get("sha256") != actual:
                failures.append(
                    f"manifest checksum stale: {entry['file']} "
                    f"(manifest {str(entry.get('sha256'))[:12]}… != file "
                    f"{actual[:12]}…)"
                )
            if entry.get("bytes") != path.stat().st_size:
                failures.append(f"manifest bytes stale: {entry['file']}")
            fresh_path = fresh_dir / entry["file"]
            if fresh_path.exists() and sha256_file(fresh_path) != actual:
                failures.append(
                    f"regen drift: {entry['file']} — run "
                    "`just eval-fixtures-gen` and commit"
                )
        for entry in committed.get("fixtures", []):
            box = entry.get("box", {})
            if not (
                0 <= box.get("x", -1)
                and 0 <= box.get("y", -1)
                and box.get("x", 0) + box.get("w", 0) <= CANVAS_WIDTH
                and box.get("y", 0) + box.get("h", 0) <= CANVAS_HEIGHT
            ):
                failures.append(f"box outside canvas: {entry['file']} {box}")
    if failures:
        print("eval-fixtures-check: FAILED", file=sys.stderr)
        for failure in failures:
            print(f"  - {failure}", file=sys.stderr)
        return 1
    total = len(committed.get("fixtures", [])) + len(committed.get("clean", []))
    print(
        f"eval-fixtures-check: OK — {total} fixtures match the generator, "
        "manifest checksums + boxes verified"
    )
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=None,
                        help="fixtures dir (default: <repo>/crates/engine/tests/fixtures/detect-eval)")
    parser.add_argument("--scene-out", type=Path, default=None,
                        help="scene-text fixtures dir (default: <repo>/crates/engine/tests/fixtures/detect-eval-scene)")
    parser.add_argument("--pack-dir", type=Path, default=None,
                        help="template pack dir (default: <repo>/templates/prod)")
    parser.add_argument("--check", action="store_true",
                        help="regenerate to temp and compare; do not write")
    args = parser.parse_args(argv)
    out = args.out or default_out()
    scene_out = args.scene_out or default_scene_out()
    pack_dir = args.pack_dir or default_pack_dir()
    if args.check:
        rc = check(out, pack_dir)
        if rc != 0:
            return rc
        return check_scene(scene_out, pack_dir)
    manifest, scene_manifest = generate_all(out, scene_out, pack_dir)
    total = len(manifest["fixtures"]) + len(manifest["clean"])
    print(f"eval-fixtures-gen: wrote {total} fixtures "
          f"({len(manifest['fixtures'])} marked + {len(manifest['clean'])} clean) to {out}")
    print(f"eval-fixtures-gen: wrote {len(scene_manifest['fixtures'])} scene-text "
          f"fixtures to {scene_out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

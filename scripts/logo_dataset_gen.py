#!/usr/bin/env python3
"""Synthetic logo dataset generator + YOLO export (P2-041, E2.4 spike).

Builds the labelled set ADR-0005 waits for (>= 500 samples) so the
go/no-go for a trained badge detector can be MEASURED instead of
asserted: the NCC heuristics are run over this set (`pf-eval --logo`)
and the headroom on the hard/novel legs is the decision input.

What the set is: the committed prod pack's 8 templates (the KNOWN
leg) plus 3 novel logo styles this script renders in-house (the
NOVEL leg — circular seal, corner ribbon, faint watermark), each
composited over the P2-026 eval-fixtures background/placement grid
(4 backgrounds x 2 placements) under 7 hard variants for the known
logos (plain, rot15, rot30, scale06, scale14, opacity05, occluded)
and 3 variants for the novel logos (plain, rot15, opacity05).
520 marked samples + 4 clean controls = 524 PNGs, canvas 800x450.

  - known:  8 templates x 4 backgrounds x 2 placements x 7 variants = 448
  - novel:  3 styles    x 4 backgrounds x 2 placements x 3 variants =  72
  - clean:  4 backgrounds (no logo)                                    =   4

Up-scales are clamped to the canvas fit (a 720 px-wide text
template at 1.4x would leave the 800 px canvas); the manifest
records the APPLIED scale, so a `scale14` fixture of that template
is honestly a 1.0889x render — the variant name states the intent,
the `scale` field states the fact.

Every fixture carries a ground-truth box in the manifest (the box
encloses the TRANSFORMED logo: rotation/scale change the box, the
placement grid is applied after the transform). The hard variants
are the ones NCC is known to lose on: rotation breaks the
template's orientation, scale jitter stresses the discrete scale
grid, halved opacity blends the mark into the background, and
occlusion (the P2-037 scenify: noise texture at 50% + radius-1
blur over the box) destroys the pixel-exact match. The novel
styles have NO pack template at all, so the matcher cannot match
them by construction — their leg measures whether ANY heuristic
match lands on the mark's box (a location detection), which is the
upper bound of what the shipped heuristics can do on unseen marks.

YOLO export (`<out>/yolo/`): `images/train/*.png` are SYMLINKS to
the dataset PNGs (one source of truth — a trainer follows them;
copying 524 PNGs would double the committed weight for zero
information), `labels/train/*.txt` carry one normalized-xywh line
per fixture (`<class> <x_center> <y_center> <w> <h>`, 6 decimals;
clean fixtures get an EMPTY label file — the YOLO background-image
convention), and `data.yaml` (`path: .`, `train`/`val`:
`images/train`, `nc: 11`, `names:` the 8 pack templates in
manifest order + the 3 novel styles). Classes are logo identities,
not kinds: a trainer learns "this mark", the kind split is the
eval's business. `val` points at the same split — this is a spike
export, not a train/val split; a training ticket owns the split.

Determinism: fixed seeds, Pillow rendering only, no timestamps in
PNG output. The pack templates are verified against
`templates/prod/manifest.json` (sha256 + bytes) BEFORE compositing,
fail-closed — same rule as `eval_fixtures_gen.py`. The novel logos
are rendered by this script (DejaVuSans, fail loudly if missing —
same rule as `templates_gen.py`); all marks are synthesized
in-house, no brand marks, no scraped assets.

Caveat (same as eval_fixtures_gen.py): the set proves the pipeline
on synthetic marks, not real logos — transfer to real-world logos
needs real-logo validation, which this spike cannot do.

Usage:
  logo_dataset_gen.py [--out DIR] [--pack-dir DIR]
                                       generate the dataset + YOLO
                                       export (defaults: <repo>/
                                       crates/engine/tests/fixtures/
                                       logo-dataset, pack
                                       <repo>/templates/prod)
  logo_dataset_gen.py --check [--out DIR] [--pack-dir DIR]
                                       regenerate to temp and compare:
                                       fixture bytes, manifest sha256/
                                       bytes/box/variant fields,
                                       fixture set, YOLO labels,
                                       data.yaml, symlink targets.
Exit 0 on success, 1 on failure. No network, no secrets, no spending.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import sys
import tempfile
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

import eval_fixtures_gen
import templates_gen

GENERATOR_VERSION = 1
CANVAS_WIDTH = eval_fixtures_gen.CANVAS_WIDTH
CANVAS_HEIGHT = eval_fixtures_gen.CANVAS_HEIGHT
MARGIN = eval_fixtures_gen.MARGIN
BACKGROUNDS = eval_fixtures_gen.BACKGROUNDS
PLACEMENTS = eval_fixtures_gen.PLACEMENTS

# Variants per origin. `rotation` degrees, `scale` factor, `opacity`
# multiplier, `occluded` flag — the manifest records the numeric
# params, not just the variant name, so a consumer never has to
# parse the name to know what was done to the logo.
KNOWN_VARIANTS: dict[str, dict] = {
    "plain": {"rotation": 0, "scale": 1.0, "opacity": 1.0, "occluded": False},
    "rot15": {"rotation": 15, "scale": 1.0, "opacity": 1.0, "occluded": False},
    "rot30": {"rotation": 30, "scale": 1.0, "opacity": 1.0, "occluded": False},
    "scale06": {"rotation": 0, "scale": 0.6, "opacity": 1.0, "occluded": False},
    "scale14": {"rotation": 0, "scale": 1.4, "opacity": 1.0, "occluded": False},
    "opacity05": {"rotation": 0, "scale": 1.0, "opacity": 0.5, "occluded": False},
    "occluded": {"rotation": 0, "scale": 1.0, "opacity": 1.0, "occluded": True},
}
NOVEL_VARIANTS: dict[str, dict] = {
    "plain": {"rotation": 0, "scale": 1.0, "opacity": 1.0, "occluded": False},
    "rot15": {"rotation": 15, "scale": 1.0, "opacity": 1.0, "occluded": False},
    "opacity05": {"rotation": 0, "scale": 1.0, "opacity": 0.5, "occluded": False},
}

# Novel logo styles (name, kind, width, height). Rendered in-house;
# generic marks an AI generator might burn in, same rule as the
# template pack (no brand marks — see 02-REQUIREMENTS/06-open-
# questions.md #16).
NOVEL_STYLES = (
    ("seal-circular", "novel", 200, 200),
    ("ribbon-corner", "novel", 360, 120),
    ("watermark-faint", "novel", 640, 80),
)

# YOLO classes: the 8 pack templates in manifest order, then the 3
# novel styles in NOVEL_STYLES order. Class ids are assigned by
# `yolo_classes()` from the loaded pack, so the order is data, not
# a second hardcoded list.
YOLO_SPLIT = "train"


def repo_root() -> Path:
    return Path(__file__).resolve().parent.parent


def default_out() -> Path:
    return (
        repo_root() / "crates" / "engine" / "tests" / "fixtures" / "logo-dataset"
    )


def default_pack_dir() -> Path:
    return repo_root() / "templates" / "prod"


def sha256_file(path: Path) -> str:
    return eval_fixtures_gen.sha256_file(path)


def render_seal(font_path: str) -> Image.Image:
    """Circular seal: two concentric rings + centred 'AI' (200x200)."""
    size = 200
    img = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    draw = ImageDraw.Draw(img)
    ink = (255, 255, 255, 217)
    draw.ellipse([4, 4, size - 5, size - 5], outline=ink, width=6)
    draw.ellipse([24, 24, size - 25, size - 25], outline=ink, width=3)
    font = ImageFont.truetype(font_path, size=64)
    text = "AI"
    tw = draw.textlength(text, font=font)
    draw.text(((size - tw) // 2, (size - 64) // 2 - 4), text, fill=ink, font=font)
    return img


def render_ribbon(font_path: str) -> Image.Image:
    """Corner ribbon: a dark pill with 'AI', rotated -30 deg (expand).
    The rotation is the style — a ribbon sits diagonally by nature —
    so the box encloses the rotated pill, transparent corners included."""
    pill = Image.new("RGBA", (360, 90), (0, 0, 0, 0))
    draw = ImageDraw.Draw(pill)
    draw.rounded_rectangle(
        [0, 0, 359, 89], radius=24, fill=(30, 30, 30, 204)
    )
    font = ImageFont.truetype(font_path, size=44)
    text = "AI"
    tw = draw.textlength(text, font=font)
    draw.text(
        ((360 - tw) // 2, (90 - 44) // 2 - 4),
        text,
        fill=(255, 255, 255, 255),
        font=font,
    )
    return pill.rotate(-30, expand=True, resample=Image.BICUBIC)


def render_watermark(font_path: str) -> Image.Image:
    """Faint watermark: large 'AI GENERATED' at alpha 70 — the glyphs
    are barely there by design (a mark the matcher must strain to see)."""
    img = Image.new("RGBA", (640, 80), (0, 0, 0, 0))
    draw = ImageDraw.Draw(img)
    font = ImageFont.truetype(font_path, size=56)
    text = "AI GENERATED"
    tw = draw.textlength(text, font=font)
    draw.text(
        ((640 - tw) // 2, (80 - 56) // 2 - 4),
        text,
        fill=(255, 255, 255, 70),
        font=font,
    )
    return img


def render_novel_logo(name: str, font_path: str) -> Image.Image:
    if name == "seal-circular":
        return render_seal(font_path)
    if name == "ribbon-corner":
        return render_ribbon(font_path)
    if name == "watermark-faint":
        return render_watermark(font_path)
    raise ValueError(f"unknown novel logo style: {name!r}")


def transform_logo(image: Image.Image, variant: dict) -> Image.Image:
    """Apply a variant's rotation/scale/opacity to a logo image.
    Occlusion is NOT a logo transform — it acts on the composited
    canvas (see `generate_pack`), so it is not applied here."""
    out = image
    if variant["scale"] != 1.0:
        w, h = out.size
        out = out.resize(
            (max(1, round(w * variant["scale"])), max(1, round(h * variant["scale"]))),
            Image.LANCZOS,
        )
    if variant["rotation"] != 0:
        out = out.rotate(
            variant["rotation"], expand=True, resample=Image.BICUBIC
        )
    if variant["opacity"] != 1.0:
        out = out.copy()
        alpha = out.getchannel("A").point(
            lambda a: round(a * variant["opacity"])
        )
        out.putalpha(alpha)
    return out


def clamped_scale(base_size: tuple[int, int], requested: float) -> float:
    """The scale actually applied for a requested up-scale: a logo
    scaled past the canvas cannot be placed (its box would leave
    the canvas, and YOLO labels must stay in 0..1), so the scale is
    clamped to the largest factor that still fits with the placement
    margin on both axes. Down-scales (<= 1.0) always fit and are
    never clamped. The manifest records the APPLIED scale, so a
    `scale14` fixture of a 720 px-wide text template is honestly a
    1.0889x render — the variant name states the intent, the `scale`
    field states the fact."""
    w, h = base_size
    fit = min(
        (CANVAS_WIDTH - 2 * MARGIN) / w,
        (CANVAS_HEIGHT - 2 * MARGIN) / h,
    )
    return min(requested, fit)


def fixture_name(logo: str, variant: str, background: str, placement: str) -> str:
    return f"{logo}-{variant}-{background}-{placement}.png"


def yolo_classes(pack_templates: list[dict]) -> list[str]:
    """Class list: pack templates in manifest order, then novel styles."""
    return [t["name"] for t in pack_templates] + [s[0] for s in NOVEL_STYLES]


def yolo_label(box: tuple[int, int, int, int], class_id: int) -> str:
    """One YOLO label line: normalized xywh, 6 decimals."""
    x, y, w, h = box
    return (
        f"{class_id} {(x + w / 2) / CANVAS_WIDTH:.6f} "
        f"{(y + h / 2) / CANVAS_HEIGHT:.6f} "
        f"{w / CANVAS_WIDTH:.6f} {h / CANVAS_HEIGHT:.6f}\n"
    )


def export_yolo(
    out_dir: Path, manifest: dict, classes: list[str]
) -> dict:
    """Write the YOLO export under <out>/yolo: symlinked train images,
    one label per fixture (empty file for clean controls), data.yaml.
    Returns the export summary (paths + counts) for the manifest."""
    yolo_dir = out_dir / "yolo"
    images_dir = yolo_dir / "images" / YOLO_SPLIT
    labels_dir = yolo_dir / "labels" / YOLO_SPLIT
    images_dir.mkdir(parents=True, exist_ok=True)
    labels_dir.mkdir(parents=True, exist_ok=True)
    class_of = {name: i for i, name in enumerate(classes)}
    marked = {f["file"] for f in manifest["fixtures"]}
    for entry in manifest["fixtures"] + manifest["clean"]:
        link = images_dir / entry["file"]
        target = Path("..") / ".." / ".." / entry["file"]
        if link.is_symlink() or link.exists():
            link.unlink()
        link.symlink_to(target)
        label_path = labels_dir / (Path(entry["file"]).stem + ".txt")
        if entry["file"] in marked:
            box = entry["box"]
            label_path.write_text(
                yolo_label(
                    (box["x"], box["y"], box["w"], box["h"]),
                    class_of[entry["logo"]],
                ),
                encoding="utf-8",
            )
        else:
            # Clean control: an empty label file marks it explicitly
            # as a background image (the YOLO convention).
            label_path.write_text("", encoding="utf-8")
    data_yaml = (
        "# YOLOv8 dataset config (P2-041 spike) — generated by "
        "scripts/logo_dataset_gen.py; do not hand-edit.\n"
        f"# path is the export dir itself (this file's directory);\n"
        f"# train/val are relative to it. `val` repeats the train\n"
        f"# split on purpose: this is a spike export, not a train/val\n"
        f"# split — a training ticket owns the split.\n"
        "path: .\n"
        f"train: images/{YOLO_SPLIT}\n"
        f"val: images/{YOLO_SPLIT}\n"
        f"nc: {len(classes)}\n"
        "names:\n"
        + "".join(f"  {i}: {name}\n" for i, name in enumerate(classes))
    )
    (yolo_dir / "data.yaml").write_text(data_yaml, encoding="utf-8")
    return {
        "format": "yolo",
        "split": YOLO_SPLIT,
        "images": len(manifest["fixtures"]) + len(manifest["clean"]),
        "labels": len(manifest["fixtures"]) + len(manifest["clean"]),
        "classes": classes,
    }


def generate_pack(out_dir: Path, pack_dir: Path) -> dict:
    """Render the dataset + YOLO export into out_dir; return the manifest."""
    out_dir.mkdir(parents=True, exist_ok=True)
    templates = eval_fixtures_gen.load_pack_templates(pack_dir)
    pack_manifest = json.loads((pack_dir / "manifest.json").read_text(encoding="utf-8"))
    font_path = templates_gen.find_font()
    classes = yolo_classes(templates)
    fixtures: list[dict] = []
    clean: list[dict] = []
    # Logos to render: (logo name, origin, kind, base image).
    logos: list[tuple[str, str, str, Image.Image]] = [
        (t["name"], "known", t["kind"], t["image"]) for t in templates
    ]
    logos += [
        (name, "novel", kind, render_novel_logo(name, font_path))
        for name, kind, _, _ in NOVEL_STYLES
    ]
    variants_of = {
        "known": KNOWN_VARIANTS,
        "novel": NOVEL_VARIANTS,
    }
    for background in BACKGROUNDS:
        bg = eval_fixtures_gen.render_background(background)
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
        for logo, origin, kind, base_image in logos:
            for variant_name, variant in variants_of[origin].items():
                # Up-scales are clamped to the canvas fit (a 720 px
                # template at 1.4x would leave the canvas); the
                # manifest records the APPLIED scale, not the request.
                applied = dict(variant)
                applied["scale"] = clamped_scale(
                    base_image.size, variant["scale"]
                )
                image = transform_logo(base_image, applied)
                for placement in PLACEMENTS:
                    box = eval_fixtures_gen.placement_box(image.size, placement)
                    name = fixture_name(logo, variant_name, background, placement)
                    path = out_dir / name
                    canvas = eval_fixtures_gen.composite(bg, image, box)
                    if variant["occluded"]:
                        canvas = eval_fixtures_gen.scenify(canvas, box)
                    canvas.save(path, format="PNG", compress_level=6)
                    x, y, w, h = box
                    fixtures.append({
                        "name": name,
                        "file": name,
                        "sha256": sha256_file(path),
                        "bytes": path.stat().st_size,
                        "logo": logo,
                        "origin": origin,
                        "kind": kind,
                        "variant": variant_name,
                        "rotation": variant["rotation"],
                        "scale": applied["scale"],
                        "opacity": variant["opacity"],
                        "occluded": variant["occluded"],
                        "background": background,
                        "placement": placement,
                        "box": {"x": x, "y": y, "w": w, "h": h},
                        "yolo_class": classes.index(logo),
                    })
    manifest = {
        "generator": "scripts/logo_dataset_gen.py",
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
        "known_variants": sorted(KNOWN_VARIANTS),
        "novel_variants": sorted(NOVEL_VARIANTS),
        "novel_styles": [s[0] for s in NOVEL_STYLES],
        "fixtures": fixtures,
        "clean": clean,
    }
    manifest["yolo"] = export_yolo(out_dir, manifest, classes)
    (out_dir / "manifest.json").write_text(
        json.dumps(manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    return manifest


def generate(out: Path, pack_dir: Path) -> dict:
    return generate_pack(out, pack_dir)


def check(out: Path, pack_dir: Path) -> int:
    """Regenerate to temp and compare: manifest, fixture set, bytes,
    sha256, box/variant fields, YOLO labels, data.yaml, symlink targets."""
    failures: list[str] = []
    manifest_path = out / "manifest.json"
    if not manifest_path.exists():
        print(f"logo-dataset-check: FAILED — missing manifest: {manifest_path}", file=sys.stderr)
        return 1
    committed = json.loads(manifest_path.read_text(encoding="utf-8"))
    with tempfile.TemporaryDirectory(prefix="logo-dataset-check-") as tmp:
        fresh_dir = Path(tmp) / "logo-dataset"
        try:
            fresh = generate(fresh_dir, pack_dir)
        except SystemExit as exc:
            print(f"logo-dataset-check: FAILED — {exc}", file=sys.stderr)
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
                    "`just logo-dataset-gen` and commit"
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
        # YOLO export: labels + data.yaml bytes, symlink targets.
        yolo_dir = out / "yolo"
        fresh_yolo_dir = fresh_dir / "yolo"
        data_yaml = yolo_dir / "data.yaml"
        if not data_yaml.exists():
            failures.append("missing YOLO data.yaml")
        elif (fresh_yolo_dir / "data.yaml").exists() and (
            data_yaml.read_text(encoding="utf-8")
            != (fresh_yolo_dir / "data.yaml").read_text(encoding="utf-8")
        ):
            failures.append("YOLO data.yaml differs from a fresh regeneration")
        for entry in committed.get("fixtures", []) + committed.get("clean", []):
            stem = Path(entry["file"]).stem
            label = yolo_dir / "labels" / YOLO_SPLIT / f"{stem}.txt"
            fresh_label = fresh_yolo_dir / "labels" / YOLO_SPLIT / f"{stem}.txt"
            if not label.exists():
                failures.append(f"missing YOLO label: {stem}.txt")
            elif fresh_label.exists() and (
                label.read_text(encoding="utf-8")
                != fresh_label.read_text(encoding="utf-8")
            ):
                failures.append(f"YOLO label differs from regeneration: {stem}.txt")
            link = yolo_dir / "images" / YOLO_SPLIT / entry["file"]
            if not link.is_symlink():
                failures.append(f"YOLO image is not a symlink: {entry['file']}")
            elif link.readlink() != Path("..") / ".." / ".." / entry["file"]:
                failures.append(
                    f"YOLO symlink target wrong: {entry['file']} -> {link.readlink()}"
                )
            elif not link.exists():
                failures.append(f"YOLO symlink dangles: {entry['file']}")
    if failures:
        print("logo-dataset-check: FAILED", file=sys.stderr)
        for failure in failures:
            print(f"  - {failure}", file=sys.stderr)
        return 1
    total = len(committed.get("fixtures", [])) + len(committed.get("clean", []))
    print(
        f"logo-dataset-check: OK — {total} fixtures match the generator, "
        "manifest checksums + boxes verified, YOLO export verified"
    )
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=None,
                        help="dataset dir (default: <repo>/crates/engine/tests/fixtures/logo-dataset)")
    parser.add_argument("--pack-dir", type=Path, default=None,
                        help="template pack dir (default: <repo>/templates/prod)")
    parser.add_argument("--check", action="store_true",
                        help="regenerate to temp and compare; do not write")
    args = parser.parse_args(argv)
    out = args.out or default_out()
    pack_dir = args.pack_dir or default_pack_dir()
    if args.check:
        return check(out, pack_dir)
    manifest = generate(out, pack_dir)
    total = len(manifest["fixtures"]) + len(manifest["clean"])
    print(f"logo-dataset-gen: wrote {total} fixtures "
          f"({len(manifest['fixtures'])} marked + {len(manifest['clean'])} clean) to {out}")
    print(f"logo-dataset-gen: wrote YOLO export ({manifest['yolo']['images']} images, "
          f"{manifest['yolo']['labels']} labels, {len(manifest['yolo']['classes'])} classes) "
          f"to {out / 'yolo'}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

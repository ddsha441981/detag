#!/usr/bin/env python3
"""Unit tests for logo_dataset_gen.py (P2-041).

Novel-logo renderers and variant transforms are pure and fast; the
full dataset generation is exercised against temp dirs (524 small
PNGs + the YOLO export, seconds). The matcher eval over the set
lives in `pf-eval --logo` (`crates/engine/tests/logo_eval.rs`),
not here.
Run: python3 -m unittest discover -s scripts -p "test_*.py"
"""

from __future__ import annotations

import hashlib
import json
import tempfile
import unittest
from pathlib import Path

import eval_fixtures_gen
import logo_dataset_gen
import templates_gen


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


class TestNovelLogos(unittest.TestCase):
    def test_three_novel_styles_render_rgba(self) -> None:
        font = templates_gen.find_font()
        for name, _, w, h in logo_dataset_gen.NOVEL_STYLES:
            img = logo_dataset_gen.render_novel_logo(name, font)
            self.assertEqual(img.mode, "RGBA", name)
            self.assertGreater(img.size[0], 0, name)
            self.assertGreater(img.size[1], 0, name)

    def test_seal_is_circular_and_centred(self) -> None:
        img = logo_dataset_gen.render_novel_logo(
            "seal-circular", templates_gen.find_font()
        )
        self.assertEqual(img.size, (200, 200))
        # Transparent corners (a circle, not a square), opaque ring.
        self.assertEqual(img.getpixel((0, 0))[3], 0)
        self.assertGreater(img.getpixel((100, 4))[3], 0)

    def test_watermark_is_faint(self) -> None:
        img = logo_dataset_gen.render_novel_logo(
            "watermark-faint", templates_gen.find_font()
        )
        alphas = {px[3] for px in img.getdata()}
        self.assertLess(max(alphas), 128)
        self.assertGreater(max(alphas), 0)

    def test_ribbon_is_rotated(self) -> None:
        img = logo_dataset_gen.render_novel_logo(
            "ribbon-corner", templates_gen.find_font()
        )
        # A -30 deg rotation of a 360x90 pill expands the canvas.
        self.assertNotEqual(img.size, (360, 90))
        self.assertGreater(img.size[0], 300)
        self.assertGreater(img.size[1], 90)

    def test_unknown_novel_style_raises(self) -> None:
        with self.assertRaises(ValueError):
            logo_dataset_gen.render_novel_logo(
                "getty-logo", templates_gen.find_font()
            )

    def test_no_brand_names_in_novel_styles(self) -> None:
        blob = " ".join(s[0] for s in logo_dataset_gen.NOVEL_STYLES).lower()
        for banned in ("getty", "shutterstock", "adobe", "dreamstime", "istock"):
            self.assertNotIn(banned, blob)


class TestTransforms(unittest.TestCase):
    def test_plain_is_identity(self) -> None:
        img = logo_dataset_gen.render_novel_logo(
            "seal-circular", templates_gen.find_font()
        )
        out = logo_dataset_gen.transform_logo(
            img, logo_dataset_gen.KNOWN_VARIANTS["plain"]
        )
        self.assertEqual(out.size, img.size)
        self.assertEqual(out.tobytes(), img.tobytes())

    def test_rotation_expands_canvas(self) -> None:
        img = logo_dataset_gen.render_novel_logo(
            "seal-circular", templates_gen.find_font()
        )
        out = logo_dataset_gen.transform_logo(
            img, logo_dataset_gen.KNOWN_VARIANTS["rot30"]
        )
        self.assertGreater(out.size[0], img.size[0])
        self.assertGreater(out.size[1], img.size[1])

    def test_scale_rounds_to_int_size(self) -> None:
        img = logo_dataset_gen.render_novel_logo(
            "seal-circular", templates_gen.find_font()
        )
        small = logo_dataset_gen.transform_logo(
            img, logo_dataset_gen.KNOWN_VARIANTS["scale06"]
        )
        self.assertEqual(small.size, (120, 120))
        big = logo_dataset_gen.transform_logo(
            img, logo_dataset_gen.KNOWN_VARIANTS["scale14"]
        )
        self.assertEqual(big.size, (280, 280))

    def test_opacity_halves_alpha(self) -> None:
        img = logo_dataset_gen.render_novel_logo(
            "seal-circular", templates_gen.find_font()
        )
        out = logo_dataset_gen.transform_logo(
            img, logo_dataset_gen.KNOWN_VARIANTS["opacity05"]
        )
        self.assertEqual(out.size, img.size)
        self.assertEqual(out.getpixel((100, 4))[3], img.getpixel((100, 4))[3] // 2)
        # The source image is untouched (copy-on-write).
        self.assertEqual(img.getpixel((100, 4))[3], 217)

    def test_upscale_clamps_to_canvas_fit(self) -> None:
        # A 720 px-wide template at 1.4x would be 1008 px on an
        # 800 px canvas: clamped to the 784 px fit (margin kept).
        self.assertAlmostEqual(
            logo_dataset_gen.clamped_scale((720, 80), 1.4), 784 / 720
        )
        # A 480 px-wide badge at 1.4x fits: no clamping.
        self.assertEqual(logo_dataset_gen.clamped_scale((480, 120), 1.4), 1.4)
        # Down-scales are never clamped.
        self.assertEqual(logo_dataset_gen.clamped_scale((720, 80), 0.6), 0.6)
        self.assertEqual(logo_dataset_gen.clamped_scale((720, 80), 1.0), 1.0)

    def test_manifest_records_applied_not_requested_scale(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "logo-dataset"
            logo_dataset_gen.generate(
                out, logo_dataset_gen.default_pack_dir()
            )
            manifest = json.loads((out / "manifest.json").read_text(encoding="utf-8"))
            wide = next(
                f for f in manifest["fixtures"]
                if f["logo"] == "text-generated-with-ai"
                and f["variant"] == "scale14"
            )
            self.assertAlmostEqual(wide["scale"], 784 / 720)
            self.assertEqual(wide["box"]["w"], 784)
            narrow = next(
                f for f in manifest["fixtures"]
                if f["logo"] == "badge-ai"
                and f["variant"] == "scale14"
            )
            self.assertEqual(narrow["scale"], 1.4)


class TestGeneration(unittest.TestCase):
    def generate_to_temp(self, tmp: str) -> Path:
        out = Path(tmp) / "logo-dataset"
        logo_dataset_gen.generate(
            out, logo_dataset_gen.default_pack_dir()
        )
        return out

    def test_five_hundred_twenty_marked_plus_four_clean(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = self.generate_to_temp(tmp)
            manifest = json.loads((out / "manifest.json").read_text(encoding="utf-8"))
            self.assertEqual(manifest["source"], "synthesized")
            self.assertEqual(manifest["pack"], "prod")
            self.assertEqual(manifest["detector_id"], "template-pack-prod-1")
            self.assertEqual(manifest["generator_version"], 1)
            self.assertEqual(len(manifest["fixtures"]), 520)
            self.assertEqual(len(manifest["clean"]), 4)
            self.assertEqual(len(list(out.glob("*.png"))), 524)

    def test_known_leg_is_448_novel_leg_is_72(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = self.generate_to_temp(tmp)
            manifest = json.loads((out / "manifest.json").read_text(encoding="utf-8"))
            known = [f for f in manifest["fixtures"] if f["origin"] == "known"]
            novel = [f for f in manifest["fixtures"] if f["origin"] == "novel"]
            self.assertEqual(len(known), 448)
            self.assertEqual(len(novel), 72)
            self.assertEqual(
                {f["variant"] for f in known},
                set(logo_dataset_gen.KNOWN_VARIANTS),
            )
            self.assertEqual(
                {f["variant"] for f in novel},
                set(logo_dataset_gen.NOVEL_VARIANTS),
            )

    def test_boxes_inside_canvas_and_placement_honest(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = self.generate_to_temp(tmp)
            manifest = json.loads((out / "manifest.json").read_text(encoding="utf-8"))
            for entry in manifest["fixtures"]:
                box = entry["box"]
                self.assertGreaterEqual(box["x"], 0)
                self.assertGreaterEqual(box["y"], 0)
                self.assertLessEqual(box["x"] + box["w"], 800)
                self.assertLessEqual(box["y"] + box["h"], 450)
                # Rotated logos have odd sizes, so the centre is
                # within half a pixel, not exact; assert the
                # placement edges instead of exact centres.
                if entry["placement"] == "corner":
                    self.assertEqual(box["x"] + box["w"], 800 - 8, entry["file"])
                    self.assertEqual(box["y"] + box["h"], 450 - 8, entry["file"])
                else:
                    cx = box["x"] + box["w"] / 2
                    cy = box["y"] + box["h"] / 2
                    self.assertAlmostEqual(cx, 400, delta=1, msg=entry["file"])
                    self.assertAlmostEqual(cy, 225, delta=1, msg=entry["file"])

    def test_manifest_sha_and_bytes_match_files(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = self.generate_to_temp(tmp)
            manifest = json.loads((out / "manifest.json").read_text(encoding="utf-8"))
            for entry in manifest["fixtures"] + manifest["clean"]:
                path = out / entry["file"]
                self.assertEqual(logo_dataset_gen.sha256_file(path), entry["sha256"])
                self.assertEqual(path.stat().st_size, entry["bytes"])

    def test_generate_twice_is_byte_identical(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out_a = Path(tmp) / "a"
            out_b = Path(tmp) / "b"
            logo_dataset_gen.generate(out_a, logo_dataset_gen.default_pack_dir())
            logo_dataset_gen.generate(out_b, logo_dataset_gen.default_pack_dir())
            # Recursive walk: every file byte-identical, every symlink
            # (the YOLO train images) pointing at the same target.
            def walk(root: Path) -> dict[str, Path]:
                return {
                    str(p.relative_to(root)): p
                    for p in sorted(root.rglob("*"))
                    if p.is_file() or p.is_symlink()
                }
            files_a, files_b = walk(out_a), walk(out_b)
            self.assertEqual(sorted(files_a), sorted(files_b))
            for name in files_a:
                path_a, path_b = files_a[name], files_b[name]
                if path_a.is_symlink() or path_b.is_symlink():
                    self.assertTrue(path_a.is_symlink(), name)
                    self.assertTrue(path_b.is_symlink(), name)
                    self.assertEqual(path_a.readlink(), path_b.readlink(), name)
                    continue
                self.assertEqual(
                    sha256_bytes(path_a.read_bytes()),
                    sha256_bytes(path_b.read_bytes()),
                    name,
                )

    def test_marked_fixture_differs_from_its_clean_background(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = self.generate_to_temp(tmp)
            manifest = json.loads((out / "manifest.json").read_text(encoding="utf-8"))
            clean_bytes = {
                c["background"]: (out / c["file"]).read_bytes()
                for c in manifest["clean"]
            }
            for entry in manifest["fixtures"]:
                self.assertNotEqual(
                    (out / entry["file"]).read_bytes(),
                    clean_bytes[entry["background"]],
                    entry["file"],
                )

    def test_check_passes_on_fresh_pack(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = self.generate_to_temp(tmp)
            self.assertEqual(
                logo_dataset_gen.check(out, logo_dataset_gen.default_pack_dir()), 0
            )

    def test_check_fails_on_tampered_fixture(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = self.generate_to_temp(tmp)
            manifest = json.loads((out / "manifest.json").read_text(encoding="utf-8"))
            path = out / manifest["fixtures"][0]["file"]
            data = bytearray(path.read_bytes())
            data[len(data) // 2] ^= 0xFF
            path.write_bytes(bytes(data))
            self.assertEqual(
                logo_dataset_gen.check(out, logo_dataset_gen.default_pack_dir()), 1
            )

    def test_check_fails_without_manifest(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "logo-dataset"
            out.mkdir()
            self.assertEqual(
                logo_dataset_gen.check(out, logo_dataset_gen.default_pack_dir()), 1
            )

    def test_occluded_differs_from_plain_twin_only_inside_box(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = self.generate_to_temp(tmp)
            manifest = json.loads((out / "manifest.json").read_text(encoding="utf-8"))
            from PIL import Image

            plain = next(
                f for f in manifest["fixtures"]
                if f["logo"] == "badge-ai"
                and f["variant"] == "plain"
                and f["background"] == "flat-light"
                and f["placement"] == "corner"
            )
            occluded = next(
                f for f in manifest["fixtures"]
                if f["logo"] == "badge-ai"
                and f["variant"] == "occluded"
                and f["background"] == "flat-light"
                and f["placement"] == "corner"
            )
            self.assertEqual(plain["box"], occluded["box"])
            plain_img = Image.open(out / plain["file"]).convert("L")
            occ_img = Image.open(out / occluded["file"]).convert("L")
            box = plain["box"]
            self.assertEqual(
                plain_img.crop((0, 0, box["x"], 450)).tobytes(),
                occ_img.crop((0, 0, box["x"], 450)).tobytes(),
                "pixels left of the box must be identical",
            )
            self.assertNotEqual(
                plain_img.crop(
                    (box["x"], box["y"], box["x"] + box["w"], box["y"] + box["h"])
                ).tobytes(),
                occ_img.crop(
                    (box["x"], box["y"], box["x"] + box["w"], box["y"] + box["h"])
                ).tobytes(),
                "pixels inside the box must differ",
            )


class TestYoloExport(unittest.TestCase):
    def generate_to_temp(self, tmp: str) -> Path:
        out = Path(tmp) / "logo-dataset"
        logo_dataset_gen.generate(
            out, logo_dataset_gen.default_pack_dir()
        )
        return out

    def test_eleven_classes_in_pack_then_novel_order(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = self.generate_to_temp(tmp)
            manifest = json.loads((out / "manifest.json").read_text(encoding="utf-8"))
            classes = manifest["yolo"]["classes"]
            self.assertEqual(len(classes), 11)
            self.assertEqual(
                classes[:8],
                [t["name"] for t in eval_fixtures_gen.load_pack_templates(
                    logo_dataset_gen.default_pack_dir()
                )],
            )
            self.assertEqual(
                classes[8:], [s[0] for s in logo_dataset_gen.NOVEL_STYLES]
            )

    def test_data_yaml_shape(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = self.generate_to_temp(tmp)
            yaml = (out / "yolo" / "data.yaml").read_text(encoding="utf-8")
            self.assertIn("path: .\n", yaml)
            self.assertIn("train: images/train\n", yaml)
            self.assertIn("val: images/train\n", yaml)
            self.assertIn("nc: 11\n", yaml)
            self.assertIn("  0: badge-ai-generated\n", yaml)
            self.assertIn("  10: watermark-faint\n", yaml)

    def test_labels_are_normalized_xywh_for_the_manifest_box(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = self.generate_to_temp(tmp)
            manifest = json.loads((out / "manifest.json").read_text(encoding="utf-8"))
            for entry in manifest["fixtures"]:
                stem = Path(entry["file"]).stem
                label = (out / "yolo" / "labels" / "train" / f"{stem}.txt").read_text(
                    encoding="utf-8"
                )
                box = entry["box"]
                expected = logo_dataset_gen.yolo_label(
                    (box["x"], box["y"], box["w"], box["h"]),
                    entry["yolo_class"],
                )
                self.assertEqual(label, expected, stem)
                parts = label.split()
                self.assertEqual(len(parts), 5)
                self.assertEqual(int(parts[0]), entry["yolo_class"])
                for value in (float(v) for v in parts[1:]):
                    self.assertGreaterEqual(value, 0.0)
                    self.assertLessEqual(value, 1.0)

    def test_clean_labels_are_empty_files(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = self.generate_to_temp(tmp)
            manifest = json.loads((out / "manifest.json").read_text(encoding="utf-8"))
            for entry in manifest["clean"]:
                stem = Path(entry["file"]).stem
                label = out / "yolo" / "labels" / "train" / f"{stem}.txt"
                self.assertTrue(label.exists(), stem)
                self.assertEqual(label.read_text(encoding="utf-8"), "", stem)

    def test_train_images_are_symlinks_to_dataset_pngs(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = self.generate_to_temp(tmp)
            manifest = json.loads((out / "manifest.json").read_text(encoding="utf-8"))
            for entry in manifest["fixtures"] + manifest["clean"]:
                link = out / "yolo" / "images" / "train" / entry["file"]
                self.assertTrue(link.is_symlink(), entry["file"])
                self.assertEqual(
                    link.readlink(), Path("..") / ".." / ".." / entry["file"]
                )
                self.assertTrue(link.exists(), entry["file"])
                self.assertEqual(
                    link.read_bytes(), (out / entry["file"]).read_bytes()
                )

    def test_yolo_label_unit(self) -> None:
        # A box at the canvas origin, full width: centre 0.5, w 1.0.
        self.assertEqual(
            logo_dataset_gen.yolo_label((0, 0, 800, 450), 3),
            "3 0.500000 0.500000 1.000000 1.000000\n",
        )
        # A 480x120 badge at the corner placement.
        self.assertEqual(
            logo_dataset_gen.yolo_label((312, 322, 480, 120), 0),
            "0 0.690000 0.848889 0.600000 0.266667\n",
        )


if __name__ == "__main__":
    unittest.main()

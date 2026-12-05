#!/usr/bin/env python3
"""Unit tests for eval_fixtures_gen.py (P2-026).

Background/placement helpers are pure and fast; the full pack
generation is exercised against temp dirs (68 small PNGs, seconds).
Run: python3 -m unittest discover -s scripts -p "test_*.py"
"""

from __future__ import annotations

import hashlib
import io
import json
import shutil
import tempfile
import unittest
from pathlib import Path

import eval_fixtures_gen


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


class TestBackgrounds(unittest.TestCase):
    def test_all_four_render_rgb_canvas_sized(self) -> None:
        for name in eval_fixtures_gen.BACKGROUNDS:
            img = eval_fixtures_gen.render_background(name)
            self.assertEqual(img.mode, "RGB")
            self.assertEqual(img.size, (800, 450), name)

    def test_flat_backgrounds_are_uniform(self) -> None:
        self.assertEqual(
            eval_fixtures_gen.render_background("flat-light").getpixel((0, 0)),
            (200, 200, 200),
        )
        self.assertEqual(
            eval_fixtures_gen.render_background("flat-dark").getpixel((799, 449)),
            (60, 60, 60),
        )

    def test_gradient_increases_left_to_right(self) -> None:
        img = eval_fixtures_gen.render_background("gradient-h")
        left = img.getpixel((0, 225))[0]
        mid = img.getpixel((400, 225))[0]
        right = img.getpixel((799, 225))[0]
        self.assertEqual(left, 40)
        self.assertLess(left, mid)
        self.assertLess(mid, right)
        self.assertEqual(right, 220)

    def test_noise_blocks_deterministic_and_varied(self) -> None:
        first = eval_fixtures_gen.render_background("noise-blocks")
        second = eval_fixtures_gen.render_background("noise-blocks")
        self.assertEqual(first.tobytes(), second.tobytes())
        self.assertGreater(len(set(first.getdata())), 50)

    def test_unknown_background_raises(self) -> None:
        with self.assertRaises(ValueError):
            eval_fixtures_gen.render_background("photo")


class TestPlacements(unittest.TestCase):
    def test_corner_is_bottom_right_with_margin(self) -> None:
        x, y, w, h = eval_fixtures_gen.placement_box((480, 120), "corner")
        self.assertEqual((w, h), (480, 120))
        self.assertEqual(x + w, 800 - eval_fixtures_gen.MARGIN)
        self.assertEqual(y + h, 450 - eval_fixtures_gen.MARGIN)

    def test_centre_is_centred(self) -> None:
        x, y, w, h = eval_fixtures_gen.placement_box((480, 120), "centre")
        self.assertEqual(x + w // 2, 400)
        self.assertEqual(y + h // 2, 225)

    def test_unknown_placement_raises(self) -> None:
        with self.assertRaises(ValueError):
            eval_fixtures_gen.placement_box((10, 10), "top-left")


class TestPackLoading(unittest.TestCase):
    def test_prod_pack_loads_eight_rgba_templates(self) -> None:
        templates = eval_fixtures_gen.load_pack_templates(
            eval_fixtures_gen.default_pack_dir()
        )
        self.assertEqual(len(templates), 8)
        for entry in templates:
            self.assertEqual(entry["image"].mode, "RGBA")
            self.assertTrue(entry["image"].size[0] > 0)

    def test_no_brand_or_stock_names(self) -> None:
        templates = eval_fixtures_gen.load_pack_templates(
            eval_fixtures_gen.default_pack_dir()
        )
        blob = " ".join(t["name"] for t in templates).lower()
        for banned in ("getty", "shutterstock", "adobe", "dreamstime", "istock"):
            self.assertNotIn(banned, blob)

    def test_missing_manifest_refuses(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(SystemExit):
                eval_fixtures_gen.load_pack_templates(Path(tmp))

    def test_non_synthetic_pack_refuses(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            pack = Path(tmp) / "pack"
            pack.mkdir()
            (pack / "manifest.json").write_text(
                json.dumps({"source": "scraped", "templates": []}), encoding="utf-8"
            )
            with self.assertRaises(SystemExit):
                eval_fixtures_gen.load_pack_templates(pack)

    def test_tampered_template_refuses(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            pack = Path(tmp) / "pack"
            shutil.copytree(eval_fixtures_gen.default_pack_dir(), pack)
            first_png = sorted(pack.glob("*.png"))[0]
            data = bytearray(first_png.read_bytes())
            data[len(data) // 2] ^= 0xFF
            first_png.write_bytes(bytes(data))
            with self.assertRaises(SystemExit):
                eval_fixtures_gen.load_pack_templates(pack)


class TestGeneration(unittest.TestCase):
    def generate_to_temp(self, tmp: str) -> Path:
        out = Path(tmp) / "detect-eval"
        eval_fixtures_gen.generate(out, eval_fixtures_gen.default_pack_dir())
        return out

    def test_sixty_four_marked_plus_four_clean(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = self.generate_to_temp(tmp)
            manifest = json.loads((out / "manifest.json").read_text(encoding="utf-8"))
            self.assertEqual(manifest["source"], "synthesized")
            self.assertEqual(manifest["pack"], "prod")
            self.assertEqual(manifest["detector_id"], "template-pack-prod-1")
            self.assertEqual(len(manifest["fixtures"]), 64)
            self.assertEqual(len(manifest["clean"]), 4)
            self.assertEqual(len(list(out.glob("*.png"))), 68)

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
                cx = box["x"] + box["w"] / 2
                cy = box["y"] + box["h"] / 2
                if entry["placement"] == "corner":
                    self.assertGreater(cx, 400, entry["file"])
                    self.assertGreater(cy, 225, entry["file"])
                else:
                    self.assertEqual(cx, 400, entry["file"])
                    self.assertEqual(cy, 225, entry["file"])

    def test_manifest_sha_and_bytes_match_files(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = self.generate_to_temp(tmp)
            manifest = json.loads((out / "manifest.json").read_text(encoding="utf-8"))
            for entry in manifest["fixtures"] + manifest["clean"]:
                path = out / entry["file"]
                self.assertEqual(eval_fixtures_gen.sha256_file(path), entry["sha256"])
                self.assertEqual(path.stat().st_size, entry["bytes"])

    def test_generate_twice_is_byte_identical(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out_a = Path(tmp) / "a"
            out_b = Path(tmp) / "b"
            eval_fixtures_gen.generate(out_a, eval_fixtures_gen.default_pack_dir())
            eval_fixtures_gen.generate(out_b, eval_fixtures_gen.default_pack_dir())
            names_a = sorted(p.name for p in out_a.iterdir())
            names_b = sorted(p.name for p in out_b.iterdir())
            self.assertEqual(names_a, names_b)
            for name in names_a:
                self.assertEqual(
                    sha256_bytes((out_a / name).read_bytes()),
                    sha256_bytes((out_b / name).read_bytes()),
                    name,
                )

    def test_marked_fixture_differs_from_its_clean_background(self) -> None:
        # A composited template must actually change pixels vs clean.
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
                eval_fixtures_gen.check(out, eval_fixtures_gen.default_pack_dir()), 0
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
                eval_fixtures_gen.check(out, eval_fixtures_gen.default_pack_dir()), 1
            )

    def test_check_fails_without_manifest(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "detect-eval"
            out.mkdir()
            self.assertEqual(
                eval_fixtures_gen.check(out, eval_fixtures_gen.default_pack_dir()), 1
            )


class TestScenePack(unittest.TestCase):
    """Scene-text pack (P2-037): 32 scene fixtures paired 1:1 with
    the overlay text fixtures — same template/background/placement/
    box, rendered as scene text instead of overlay text."""

    def generate_scene_to_temp(self, tmp: str) -> tuple[Path, Path]:
        out = Path(tmp) / "detect-eval"
        scene_out = Path(tmp) / "detect-eval-scene"
        eval_fixtures_gen.generate_all(
            out, scene_out, eval_fixtures_gen.default_pack_dir()
        )
        return out, scene_out

    def test_thirty_two_scene_text_fixtures(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            _, scene_out = self.generate_scene_to_temp(tmp)
            manifest = json.loads((scene_out / "manifest.json").read_text(encoding="utf-8"))
            self.assertEqual(manifest["source"], "synthesized")
            self.assertEqual(manifest["generator_version"], 2)
            self.assertEqual(len(manifest["fixtures"]), 32)
            self.assertEqual(len(list(scene_out.glob("*.png"))), 32)
            kinds = {entry["kind"] for entry in manifest["fixtures"]}
            self.assertEqual(kinds, {"scene-text"})

    def test_scene_pairs_with_overlay_twin(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out, scene_out = self.generate_scene_to_temp(tmp)
            overlay = json.loads((out / "manifest.json").read_text(encoding="utf-8"))
            scene = json.loads((scene_out / "manifest.json").read_text(encoding="utf-8"))
            twins = {entry["file"]: entry for entry in overlay["fixtures"]}
            for entry in scene["fixtures"]:
                twin = twins[entry["paired_overlay"]]
                self.assertEqual(twin["box"], entry["box"], entry["file"])
                self.assertEqual(twin["background"], entry["background"], entry["file"])
                self.assertEqual(twin["template"], entry["template"], entry["file"])
                # The scene twin differs from its overlay twin (the
                # scene acted on the text) but only inside the box.
                from PIL import Image

                overlay_img = Image.open(out / entry["paired_overlay"]).convert("L")
                scene_img = Image.open(scene_out / entry["file"]).convert("L")
                box = entry["box"]
                self.assertEqual(
                    overlay_img.crop((0, 0, box["x"], 450)).tobytes(),
                    scene_img.crop((0, 0, box["x"], 450)).tobytes(),
                    f"pixels left of the box must be identical: {entry['file']}",
                )
                self.assertNotEqual(
                    overlay_img.crop(
                        (box["x"], box["y"], box["x"] + box["w"], box["y"] + box["h"])
                    ).tobytes(),
                    scene_img.crop(
                        (box["x"], box["y"], box["x"] + box["w"], box["y"] + box["h"])
                    ).tobytes(),
                    f"pixels inside the box must differ: {entry['file']}",
                )

    def test_scene_check_passes_on_fresh_pack(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            _, scene_out = self.generate_scene_to_temp(tmp)
            self.assertEqual(
                eval_fixtures_gen.check_scene(
                    scene_out, eval_fixtures_gen.default_pack_dir()
                ),
                0,
            )

    def test_scene_check_fails_on_tampered_fixture(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            _, scene_out = self.generate_scene_to_temp(tmp)
            manifest = json.loads((scene_out / "manifest.json").read_text(encoding="utf-8"))
            path = scene_out / manifest["fixtures"][0]["file"]
            data = bytearray(path.read_bytes())
            data[len(data) // 2] ^= 0xFF
            path.write_bytes(bytes(data))
            self.assertEqual(
                eval_fixtures_gen.check_scene(
                    scene_out, eval_fixtures_gen.default_pack_dir()
                ),
                1,
            )


if __name__ == "__main__":
    unittest.main()

"""Unit tests for scripts/export_onnx.py and scripts/gen_ort_identity.py.

Stdlib only. The opset / fixture-regeneration tests need the ``onnx``
package and skip cleanly without it (CI runs this file with plain
``python3 -m unittest discover``; the heavy torch/paddle exports are
never run here -- see docs/onnx-reproduction.md).
"""

import hashlib
import importlib.util
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import export_onnx  # noqa: E402

ONNX_SPEC = importlib.util.find_spec("onnx")
SCRIPTS_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPTS_DIR.parent


def _registry(tmp, entries):
    path = tmp / "registry.json"
    path.write_text(json.dumps({"registry_version": 1, "models": entries}),
                    encoding="utf-8")
    return path


def _args(command, **kwargs):
    ns = type("NS", (), {"command": command, **kwargs})()
    return ns


class TestVerify(unittest.TestCase):
    def test_all_match_passes(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            data = b"fake-model-bytes"
            entry = {"model_id": "m1", "file": "m1.onnx",
                     "sha256": hashlib.sha256(data).hexdigest(),
                     "license": "Apache-2.0", "source_url": "file:///none"}
            reg = _registry(tmp, [entry])
            (tmp / "m1.onnx").write_bytes(data)
            rc = export_onnx.cmd_verify(_args("verify", dir=tmp, registry=reg))
            self.assertEqual(rc, 0)

    def test_tampered_file_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            entry = {"model_id": "m1", "file": "m1.onnx",
                     "sha256": hashlib.sha256(b"real").hexdigest(),
                     "license": "Apache-2.0", "source_url": "file:///none"}
            reg = _registry(tmp, [entry])
            (tmp / "m1.onnx").write_bytes(b"tampered")
            rc = export_onnx.cmd_verify(_args("verify", dir=tmp, registry=reg))
            self.assertEqual(rc, 1)

    def test_missing_file_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            entry = {"model_id": "m1", "file": "m1.onnx",
                     "sha256": hashlib.sha256(b"real").hexdigest(),
                     "license": "Apache-2.0", "source_url": "file:///none"}
            reg = _registry(tmp, [entry])
            rc = export_onnx.cmd_verify(_args("verify", dir=tmp, registry=reg))
            self.assertEqual(rc, 1)


class TestFetch(unittest.TestCase):
    def test_fetch_from_file_url_then_verify(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            src = tmp / "upstream.onnx"
            src.write_bytes(b"upstream-bytes")
            entry = {"model_id": "m1", "file": "m1.onnx",
                     "sha256": hashlib.sha256(b"upstream-bytes").hexdigest(),
                     "license": "Apache-2.0",
                     "source_url": src.as_uri()}
            reg = _registry(tmp, [entry])
            out = tmp / "out"
            rc = export_onnx.cmd_fetch(
                _args("fetch", dir=out, registry=reg))
            self.assertEqual(rc, 0)
            self.assertEqual((out / "m1.onnx").read_bytes(), b"upstream-bytes")

    def test_fetch_wrong_sha_deleted_and_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            src = tmp / "upstream.onnx"
            src.write_bytes(b"wrong-bytes")
            entry = {"model_id": "m1", "file": "m1.onnx",
                     "sha256": hashlib.sha256(b"expected-bytes").hexdigest(),
                     "license": "Apache-2.0",
                     "source_url": src.as_uri()}
            reg = _registry(tmp, [entry])
            out = tmp / "out"
            rc = export_onnx.cmd_fetch(
                _args("fetch", dir=out, registry=reg))
            self.assertEqual(rc, 1)
            self.assertFalse((out / "m1.onnx").exists())
            self.assertFalse((out / "m1.onnx.download").exists())


class TestCheckExport(unittest.TestCase):
    def test_match_passes_mismatch_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            good = tmp / "good.onnx"
            good.write_bytes(b"exported")
            bad = tmp / "bad.onnx"
            bad.write_bytes(b"different")
            entry = {"model_id": "m1", "file": "m1.onnx",
                     "sha256": hashlib.sha256(b"exported").hexdigest(),
                     "license": "Apache-2.0", "source_url": "file:///none"}
            reg = _registry(tmp, [entry])
            self.assertEqual(export_onnx.cmd_check_export(
                _args("check-export", model_id="m1", file=good,
                      registry=reg)), 0)
            self.assertEqual(export_onnx.cmd_check_export(
                _args("check-export", model_id="m1", file=bad,
                      registry=reg)), 1)
            self.assertEqual(export_onnx.cmd_check_export(
                _args("check-export", model_id="nope", file=good,
                      registry=reg)), 2)


class TestPlan(unittest.TestCase):
    def test_big_lama_plan_pins_opset_17_and_torch_2_3(self):
        plan = export_onnx.PLANS["big-lama"]
        self.assertIn("opset_version=17", plan)
        self.assertIn("torch==2.3.0", plan)
        self.assertIn("1faef5301d78db7dda502fe59966957ec4b79dd64e16f03ed96913c7a4eb68d6",
                      plan)

    def test_ppocr_plan_pins_opset_14(self):
        plan = export_onnx.PLANS["pp-ocrv5-mobile-det"]
        self.assertIn("opset_version 14", plan)
        self.assertIn("inference.json", plan)
        self.assertIn("d7fe3ea74652890722c0f4d02458b7261d9f5ae6c92904d05707c9eb155c7924",
                      plan)

    def test_unknown_plan_is_usage_error(self):
        rc = export_onnx.cmd_plan(_args("plan", model_id="nope"))
        self.assertEqual(rc, 2)


@unittest.skipUnless(ONNX_SPEC is not None, "onnx package not installed")
class TestOpset(unittest.TestCase):
    def test_identity_fixture_opset_13(self):
        fixture = REPO_ROOT / "crates" / "engine" / "tests" / "fixtures" / "ort-identity-v1.onnx"
        import onnx

        model = onnx.load(str(fixture))
        self.assertEqual([(o.domain, o.version) for o in model.opset_import],
                         [("", 13)])
        self.assertEqual(model.ir_version, 8)
        self.assertEqual(model.model_version, 1)
        self.assertEqual(
            hashlib.sha256(fixture.read_bytes()).hexdigest(),
            "b9a646318b29d36ad4e594f7cc7ec8eac53136d7790a892c935e1bef18a52ccb")

    def test_gen_ort_identity_reproduces_committed_fixture(self):
        proc = subprocess.run(
            [sys.executable, str(SCRIPTS_DIR / "gen_ort_identity.py"),
             "--check"],
            capture_output=True, text=True, timeout=120)
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)


if __name__ == "__main__":
    unittest.main()

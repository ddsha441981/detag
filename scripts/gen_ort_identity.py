"""Regenerate the P2-033 ort bootstrap fixture (P2-098).

Writes a minimal Identity ONNX model to
``crates/engine/tests/fixtures/ort-identity-v1.onnx`` (default).
Deterministic: fixed producer / model_version / opset, no timestamps
in the model proto, so re-running it reproduces the committed file
byte-for-byte (sha256 b9a646318b29d36ad4e594f7cc7ec8eac53136d7790a892c935e1bef18a52ccb).

Needs the ``onnx`` package (pip install onnx). Authoring-time tool,
not a runtime dependency.
"""

import argparse
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_OUT = REPO_ROOT / "crates" / "engine" / "tests" / "fixtures" / "ort-identity-v1.onnx"
EXPECTED_SHA256 = "b9a646318b29d36ad4e594f7cc7ec8eac53136d7790a892c935e1bef18a52ccb"


def generate(out_path):
    import onnx
    from onnx import helper, TensorProto

    node = helper.make_node("Identity", ["input"], ["output"], name="identity")
    graph = helper.make_graph(
        [node],
        "identity",
        [helper.make_tensor_value_info("input", TensorProto.FLOAT, [1])],
        [helper.make_tensor_value_info("output", TensorProto.FLOAT, [1])],
    )
    model = helper.make_model(
        graph,
        producer_name="detag-fixture",
        producer_version="1",
        opset_imports=[helper.make_opsetid("", 13)],
    )
    model.ir_version = 8
    model.model_version = 1
    onnx.checker.check_model(model)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    onnx.save(model, str(out_path))
    print(f"saved {out_path}, model_version = {model.model_version}")
    return 0


def main(argv=None):
    parser = argparse.ArgumentParser(
        description="Regenerate the ort Identity test fixture.")
    parser.add_argument("--out", type=Path, default=DEFAULT_OUT,
                        help="output path (default: the committed fixture)")
    parser.add_argument("--check", action="store_true",
                        help="regenerate to a temp file and compare its sha "
                             "to the committed fixture instead of writing it")
    args = parser.parse_args(argv)
    try:
        import onnx  # noqa: F401
    except ImportError:
        print("onnx package not installed: pip install onnx")
        return 2
    if args.check:
        import hashlib
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp) / "ort-identity-v1.onnx"
            generate(tmp_path)
            got = hashlib.sha256(tmp_path.read_bytes()).hexdigest()
            if got == EXPECTED_SHA256:
                print(f"OK: regenerated fixture sha256 matches committed file")
                return 0
            print("FAIL: regenerated fixture sha256 mismatch")
            print(f"  expected {EXPECTED_SHA256}")
            print(f"  got      {got}")
            return 1
    return generate(args.out)


if __name__ == "__main__":
    sys.exit(main())

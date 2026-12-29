"""Reproduce the repo's ONNX model files from upstream (P2-098).

The two boot-downloaded models are pinned in ``models/registry.json``
(model id, file, sha256, license, source URL). This script is the
machine-checkable half of the reproduction procedure; the step-by-step
instructions live in ``docs/onnx-reproduction.md``.

Subcommands (stdlib only; the ``opset`` subcommand needs the ``onnx``
package, which is optional everywhere else):

  verify [--dir DIR] [--registry PATH]
      sha256-check every registry entry against the artifacts in DIR.
      DIR defaults to $PF_ENGINE_MODELS_DIR, else
      ``.scratch/p2-045-verify`` (the local probe copies). Never
      downloads: a missing file is a failure, not a fetch.

  fetch [--dir DIR] [--registry PATH]
      Download any registry artifact missing from DIR from its pinned
      ``source_url`` (streaming, chunked sha256 while downloading),
      then verify it. A download whose sha does not match the registry
      is deleted and reported -- never left in place, never re-pinned.

  check-export <model-id> <file>
      The gate after a hand-run export: sha256-check a freshly
      exported file against the registry entry. A mismatch is a
      FAILURE: do not ship the file and do not silently re-pin --
      see docs/onnx-reproduction.md (mismatch policy).

  opset <file>...
      Print the measured opset / IR version / producer / model
      version / inputs / outputs of ONNX files (needs ``onnx``).

  plan <model-id>
      Print the exact pinned reproduction commands for a model id
      (``big-lama``, ``pp-ocrv5-mobile-det``) or the in-house fixture
      (``ort-identity``). The plan is documentation the machine can
      print; the heavy exports themselves run by hand on a machine
      with the pinned toolchain (torch / paddle2onnx are not
      installed here and are not vendored).

Exit codes: 0 all checks pass; 1 a sha/presence check failed;
2 usage error or a required optional dependency is missing.
"""

import argparse
import hashlib
import json
import os
import sys
import urllib.request
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_REGISTRY = REPO_ROOT / "models" / "registry.json"
DEFAULT_VERIFY_DIR = REPO_ROOT / ".scratch" / "p2-045-verify"

# Pinned reproduction plans. Versions and opsets are facts measured
# from the pinned artifacts and the upstream export sources -- see
# docs/onnx-reproduction.md. Do not bump them without an ADR.
PLANS = {
    "big-lama": """Reproduce lama_fp32.onnx (opset 17, torch 2.3.0) from upstream:
  1. Weights (Apache-2.0, as LaMa's README names):
       curl -LJO https://huggingface.co/smartywu/big-lama/resolve/main/big-lama.zip
       unzip big-lama.zip            # big-lama/models/best.ckpt + big-lama/config.yaml
  2. Code (advimman/lama, Apache-2.0):
       git clone https://github.com/advimman/lama.git
  3. Export environment (the Carve export notebook's deps; torch pinned
     to 2.3.0 -- the producer version measured in the pinned file):
       pip install torch==2.3.0 omegaconf webdataset pytorch_lightning kornia==0.5.0 onnx onnxruntime
  4. Export with the Carve notebook (export_LaMa_to_onnx.ipynb in
     github.com/Carve-Photos/lama): wrapper masks the image, concats
     the mask, runs the generator, composites mask*pred + (1-mask)*image,
     clamps *255; config.generator.resnet_conv_kwargs.use_jit = True
     (JIT FourierUnit, required for export); then:
       torch.onnx.export(model, (rand(1,3,512,512), rand(1,1,512,512)),
           "lama_fp32.onnx", input_names=["image","mask"],
           output_names=["output"],
           dynamic_axes={"image":{0:"batch"},"mask":{0:"batch"},"output":{0:"batch"}},
           export_params=True, do_constant_folding=True,
           opset_version=17, verbose=False)
  5. Gate the output (never ship an unchecked export):
       python3 scripts/export_onnx.py check-export big-lama lama_fp32.onnx
     Expected sha256: 1faef5301d78db7dda502fe59966957ec4b79dd64e16f03ed96913c7a4eb68d6
     A mismatch is NOT a re-pin: see docs/onnx-reproduction.md.""",
    "pp-ocrv5-mobile-det": """Reproduce PP-OCRv5_mobile_det_infer.onnx (opset 14) from upstream:
  1. Official Paddle 3.0.0 inference bundle (Apache-2.0):
       curl -LO https://paddle-model-ecology.bj.bcebos.com/paddlex/official_inference_model/paddle3.0.0/PP-OCRv5_mobile_det_infer.tar
       tar xf PP-OCRv5_mobile_det_infer.tar   # PP-OCRv5_mobile_det_infer/inference.json + inference.pdiparams
     (PP-OCRv5 ships inference.json, not inference.pdmodel, under Paddle 3.0.)
  2. Convert with the official Paddle2ONNX tool (PaddleOCR paddle2onnx doc):
       pip install paddle2onnx
       paddle2onnx --model_dir PP-OCRv5_mobile_det_infer \\
           --model_filename inference.json \\
           --params_filename inference.pdiparams \\
           --save_file PP-OCRv5_mobile_det_infer.onnx \\
           --opset_version 14 --enable_onnx_checker True
     Opset 14 is the MEASURED opset of the pinned file (not the doc
     example's 11): the mirror artifact was exported at 14.
  3. Gate the output (never ship an unchecked export):
       python3 scripts/export_onnx.py check-export pp-ocrv5-mobile-det PP-OCRv5_mobile_det_infer.onnx
     Expected sha256: d7fe3ea74652890722c0f4d02458b7261d9f5ae6c92904d05707c9eb155c7924
     A mismatch is NOT a re-pin: see docs/onnx-reproduction.md.""",
    "ort-identity": """Reproduce crates/engine/tests/fixtures/ort-identity-v1.onnx (opset 13):
  The fixture is in-house (not upstream): regenerate it deterministically
  with the committed generator (fixed producer/model_version/opset,
  no timestamps in the model proto):
       pip install onnx
       python3 scripts/gen_ort_identity.py
       python3 scripts/export_onnx.py opset crates/engine/tests/fixtures/ort-identity-v1.onnx
  Expected sha256: b9a646318b29d36ad4e594f7cc7ec8eac53136d7790a892c935e1bef18a52ccb
  (opset 13, ir_version 8, model_version 1).""",
}


def load_registry(path):
    with open(path, encoding="utf-8") as fh:
        data = json.load(fh)
    entries = {}
    for model in data["models"]:
        entries[model["model_id"]] = model
    return entries


def sha256_file(path):
    digest = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def default_verify_dir():
    env_dir = os.environ.get("PF_ENGINE_MODELS_DIR")
    if env_dir:
        return Path(env_dir)
    return DEFAULT_VERIFY_DIR


def cmd_verify(args):
    entries = load_registry(args.registry)
    failures = []
    for model_id, model in sorted(entries.items()):
        path = args.dir / model["file"]
        if not path.is_file():
            print(f"FAIL {model_id}: missing {path}")
            failures.append(model_id)
            continue
        got = sha256_file(path)
        if got == model["sha256"]:
            print(f"OK   {model_id}: {model['file']} sha256 matches registry")
        else:
            print(f"FAIL {model_id}: {model['file']} sha256 mismatch")
            print(f"     expected {model['sha256']}")
            print(f"     got      {got}")
            failures.append(model_id)
    if failures:
        print(f"verify FAILED: {len(failures)} model(s) mismatched or missing: "
              + ", ".join(failures))
        return 1
    print(f"verify OK: {len(entries)} model(s) match the registry")
    return 0


def cmd_fetch(args):
    entries = load_registry(args.registry)
    args.dir.mkdir(parents=True, exist_ok=True)
    for model_id, model in sorted(entries.items()):
        path = args.dir / model["file"]
        if path.is_file() and sha256_file(path) == model["sha256"]:
            print(f"OK   {model_id}: {model['file']} already present, sha matches")
            continue
        print(f"FETCH {model_id}: {model['source_url']} -> {path}")
        digest = hashlib.sha256()
        tmp = path.with_suffix(path.suffix + ".download")
        try:
            with urllib.request.urlopen(model["source_url"]) as resp, \
                    open(tmp, "wb") as fh:
                for chunk in iter(lambda: resp.read(1024 * 1024), b""):
                    digest.update(chunk)
                    fh.write(chunk)
        except Exception as exc:  # noqa: BLE001 - report and fail, never half-fetch
            print(f"FAIL {model_id}: download failed: {exc}")
            tmp.unlink(missing_ok=True)
            return 1
        if digest.hexdigest() != model["sha256"]:
            print(f"FAIL {model_id}: downloaded sha mismatch -- deleting {tmp}")
            print(f"     expected {model['sha256']}")
            print(f"     got      {digest.hexdigest()}")
            tmp.unlink(missing_ok=True)
            return 1
        tmp.replace(path)
        print(f"OK   {model_id}: downloaded, sha256 matches registry")
    return cmd_verify(args)


def cmd_check_export(args):
    entries = load_registry(args.registry)
    model = entries.get(args.model_id)
    if model is None:
        print(f"unknown model id: {args.model_id} "
              f"(known: {', '.join(sorted(entries))})")
        return 2
    if not args.file.is_file():
        print(f"FAIL {args.model_id}: no such file: {args.file}")
        return 1
    got = sha256_file(args.file)
    if got == model["sha256"]:
        print(f"OK   {args.model_id}: {args.file} sha256 matches registry")
        return 0
    print(f"FAIL {args.model_id}: exported file does NOT match the registry pin")
    print(f"     expected {model['sha256']}")
    print(f"     got      {got}")
    print("     Do NOT ship this file and do NOT re-pin silently -- "
          "see docs/onnx-reproduction.md (mismatch policy).")
    return 1


def cmd_opset(args):
    try:
        import onnx
    except ImportError:
        print("onnx package not installed: pip install onnx")
        return 2
    for path in args.files:
        model = onnx.load(str(path))
        opsets = ", ".join(
            f"{op.domain or '(default)'}:{op.version}"
            for op in model.opset_import
        )
        ins = ", ".join(
            f"{i.name}{[d.dim_param or d.dim_value for d in i.type.tensor_type.shape.dim]}"
            for i in model.graph.input
        )
        outs = ", ".join(
            f"{o.name}{[d.dim_param or d.dim_value for d in o.type.tensor_type.shape.dim]}"
            for o in model.graph.output
        )
        print(f"{path}: opset {opsets}, ir_version {model.ir_version}, "
              f"model_version {model.model_version}, "
              f"producer {model.producer_name} {model.producer_version}, "
              f"sha256 {sha256_file(path)}")
        print(f"  inputs: {ins}")
        print(f"  outputs: {outs}")
    return 0


def cmd_plan(args):
    plan = PLANS.get(args.model_id)
    if plan is None:
        known = sorted(list(PLANS))
        print(f"unknown model id: {args.model_id} (known: {', '.join(known)})")
        return 2
    print(plan)
    return 0


def build_parser():
    parser = argparse.ArgumentParser(
        description="Reproduce the repo's ONNX model files from upstream.")
    sub = parser.add_subparsers(dest="command", required=True)

    p = sub.add_parser("verify", help="sha256-check registry artifacts in a dir")
    p.add_argument("--dir", type=Path, default=None,
                   help="dir holding the artifacts (default: "
                        "$PF_ENGINE_MODELS_DIR or .scratch/p2-045-verify)")
    p.add_argument("--registry", type=Path, default=DEFAULT_REGISTRY)
    p.set_defaults(func=cmd_verify)

    p = sub.add_parser("fetch", help="download missing registry artifacts, then verify")
    p.add_argument("--dir", type=Path, default=None)
    p.add_argument("--registry", type=Path, default=DEFAULT_REGISTRY)
    p.set_defaults(func=cmd_fetch)

    p = sub.add_parser("check-export",
                       help="sha-gate a freshly exported file against the registry")
    p.add_argument("model_id")
    p.add_argument("file", type=Path)
    p.add_argument("--registry", type=Path, default=DEFAULT_REGISTRY)
    p.set_defaults(func=cmd_check_export)

    p = sub.add_parser("opset", help="report opset/IR/producer/IO of ONNX files")
    p.add_argument("files", type=Path, nargs="+")
    p.set_defaults(func=cmd_opset)

    p = sub.add_parser("plan", help="print the pinned reproduction plan for a model")
    p.add_argument("model_id")
    p.set_defaults(func=cmd_plan)
    return parser


def main(argv=None):
    parser = build_parser()
    args = parser.parse_args(argv)
    if getattr(args, "dir", None) is None and args.command in ("verify", "fetch"):
        args.dir = default_verify_dir()
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main())

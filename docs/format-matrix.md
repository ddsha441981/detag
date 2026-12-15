# Format matrix — decode, encode, metadata, caveats

P2-062 (ADR-0124), expanded P2-070 (ADR-0132) with the E2.6
outcomes. One row per sniffed kind (P2-001). The encode column is
the P2-059 policy (`crates/engine/src/encode.rs`, FR-Q-03): output
format always equals source format — a container or codec swap is
never a silent choice. The numbers below are the policy floors; a
later ticket may raise quality above a floor (the P2-060 JPEG
ladder) but never below it. Linked from the quality policy
(`02-REQUIREMENTS/04-quality-policy.md` §2).

| Format | Decode (intake) | Encode (output) | Metadata | Caveats |
|---|---|---|---|---|
| JPEG | `image` jpeg, 8-bit | q95 floor, ladder `max(95, estimated source q)`, 4:4:4 (P2-060) | ICC byte-identical (P2-063), EXIF/XMP stripped by default (P2-064), JFIF DPI preserved (P2-065) | Alpha/16-bit fail closed — JPEG cannot carry them |
| PNG | `image` png, 8/16-bit preserved | lossless at source bit depth, Best + adaptive filter, unmasked-region hash verified, mismatch = PF-4006 (P2-061) | ICC byte-identical (P2-063), EXIF/text chunks stripped by default (P2-064), pHYs DPI preserved (P2-065) | Float channels fail closed |
| WebP | `image` webp (VP8/VP8L), 8-bit | lossless source stays lossless; lossy source policy q90 but encoded lossless VP8L in v1 — bit-exact, floor exceeded (ADR-0124) | ICC byte-identical (P2-063), EXIF/XMP chunks stripped by default (P2-064), no DPI carrier (P2-065) | No lossy encoder in-tree (needs libwebp); Rgb8/Rgba8 only; measured size cost 6.66–8.59x on lossy sources (P2-067 bench, ceiling 10.0) |
| TIFF | `image` tiff behind default `tiff` feature, 8/16-bit | lossless at source bit depth (policy P2-059; encoder path with the E2.8 facade) | ICC/EXIF/DPI policy P2-063..P2-065 applies when the encoder lands | Feature-gated decode fails closed when off |
| AVIF | `image` avif-native (libdav1d) behind opt-in `avif` feature | q90, ravif speed 8, behind the same `avif` feature (ADR-0124); decode-back dims verified, mismatch = PF-4006 | ICC byte-identical (P2-063), EXIF stripped by default (P2-064), no DPI carrier (P2-065) | Encode is slow (probe: 512x512 release, speed 8 = 1126 ms); 8-bit Rgb8/Rgba8 only; without the feature, policy and encode fail closed |
| MP4 | container probe (Phase 3) | H.264 CRF 16 ceiling, preset slow, yuv420p, audio `-c:a copy` (policy P2-059; encoder Phase 3) | Phase 3 | Container stays the source container |
| MKV | container probe (Phase 3) | H.264 CRF 16 ceiling, preset slow, yuv420p, audio `-c:a copy` | Phase 3 | Container stays the source container |
| WebM | container probe (Phase 3) | H.264 CRF 16 ceiling, preset slow, yuv420p, audio `-c:a copy` | Phase 3 | Container stays the source container; Phase 3 owns any codec-swap rule |

Rules that hold for every row:

- **Format preserved.** Output kind == source kind (FR-D-07).
- **Fail closed, never degrade silently.** An unsupported colour
  type, a disabled feature, or a decode-back mismatch returns an
  error — a round-trip mismatch is PF-4006, a pipeline bug, never
  a degraded file handed to the user (P2-061/P2-062).
- **Corrupted-output guard (P2-069, ADR-0131).** Every encoder
  path ends with `verify_encoded_output`: non-empty bytes, re-sniff
  must equal the intended kind (format swap refused), force-decode
  through intake as that kind (corrupt/truncated refused;
  feature-off and video kinds fail closed — unprovable bytes are
  never delivered), decoded dims must equal the reference. Any
  mismatch is PF-4006 and the bytes are never returned; the E2.8
  facade re-runs the guard at delivery as defense in depth.
- **Metadata policy (P2-063..P2-065).** ICC profiles are embedded
  verbatim and binary-compared after encode (mismatch = PF-4006,
  bytes never returned). EXIF/XMP are stripped by default for
  privacy (orientation already applied at intake); the per-job
  `KeepExif` override is documented as risky (NFR-43). DPI is
  preserved where the container carries it (JPEG JFIF density,
  PNG pHYs, per-axis so aspect never changes); WebP/AVIF have no
  DPI carrier. No encoder path embeds or strips metadata silently
  — the policy is proven by post-encode container scan.
- **Naming/keys (P2-066, ADR-0128).** Artifact storage keys follow
  ADR-0011 (`{env}/{yyyy-mm}/{job_id}/{artifact_type}.{ext}`),
  validated segment-by-segment so PII cannot enter a key; the
  download filename mirrors the input stem + suffix, and the
  content-type is set from the sniffed kind.
- **Settings are recorded**, not implied: every encoder path
  returns a report struct with the settings summary for the
  quality report.
- **Measured, not assumed (P2-067/P2-068).** Encode bench per
  format/tier (512/1080p/4K) with size-ratio ceilings — jpeg
  1.34–1.37x (ceiling 1.6), png 0.92–1.04x (ceiling 1.2), webp
  6.66–8.59x (ceiling 10.0, the lossless-over-lossy cost above) —
  plus a >10% mean-regression gate (`just bench-check`). The
  encode suite round-trips every format from the outside
  (format/dims/ICC/DPI/settings asserted, decode-back verified).

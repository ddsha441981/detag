# Format matrix — decode, encode, metadata, caveats

P2-062 (ADR-0124). One row per sniffed kind (P2-001). The encode
column is the P2-059 policy (`crates/engine/src/encode.rs`,
FR-Q-03): output format always equals source format — a container
or codec swap is never a silent choice. P2-070 expands this doc
and links it from the quality policy; the numbers below are the
policy floors, and a later ticket may raise quality above a floor
(the P2-060 JPEG ladder) but never below it.

| Format | Decode (intake) | Encode (output) | Metadata | Caveats |
|---|---|---|---|---|
| JPEG | `image` jpeg, 8-bit | q95 floor, ladder `max(95, estimated source q)`, 4:4:4 (P2-060) | ICC P2-063, EXIF strip P2-064, DPI P2-065 | Alpha/16-bit fail closed — JPEG cannot carry them |
| PNG | `image` png, 8/16-bit preserved | lossless at source bit depth, Best + adaptive filter, unmasked-region hash verified, mismatch = PF-4006 (P2-061) | ICC/EXIF/DPI P2-063..P2-065 | Float channels fail closed |
| WebP | `image` webp (VP8/VP8L), 8-bit | lossless source stays lossless; lossy source policy q90 but encoded lossless VP8L in v1 — bit-exact, floor exceeded (ADR-0124) | ICC/EXIF/DPI P2-063..P2-065 | No lossy encoder in-tree (needs libwebp); size cost measured by the P2-067 bench; Rgb8/Rgba8 only |
| TIFF | `image` tiff behind default `tiff` feature, 8/16-bit | lossless at source bit depth (policy P2-059; encoder path with the E2.8 facade) | ICC/EXIF/DPI P2-063..P2-065 | Feature-gated decode fails closed when off |
| AVIF | `image` avif-native (libdav1d) behind opt-in `avif` feature | q90, ravif speed 8, behind the same `avif` feature (ADR-0124); decode-back dims verified, mismatch = PF-4006 | ICC/EXIF/DPI P2-063..P2-065 | Encode is slow (probe: 512×512 release, speed 8 = 1126 ms); 8-bit Rgb8/Rgba8 only; without the feature, policy and encode fail closed |
| MP4 | container probe (Phase 3) | H.264 CRF 16 ceiling, preset slow, yuv420p, audio `-c:a copy` (policy P2-059; encoder Phase 3) | Phase 3 | Container stays the source container |
| MKV | container probe (Phase 3) | H.264 CRF 16 ceiling, preset slow, yuv420p, audio `-c:a copy` | Phase 3 | Container stays the source container |
| WebM | container probe (Phase 3) | H.264 CRF 16 ceiling, preset slow, yuv420p, audio `-c:a copy` | Phase 3 | Container stays the source container; Phase 3 owns any codec-swap rule |

Rules that hold for every row:

- **Format preserved.** Output kind == source kind (FR-D-07).
- **Fail closed, never degrade silently.** An unsupported colour
  type, a disabled feature, or a decode-back mismatch returns an
  error — a round-trip mismatch is PF-4006, a pipeline bug, never
  a degraded file handed to the user (P2-061/P2-062, guard P2-069).
- **Settings are recorded**, not implied: every encoder path
  returns a report struct with the settings summary for the
  quality report.
- **Metadata is its own ticket**: ICC preservation (P2-063),
  EXIF strip-by-default (P2-064), DPI/aspect (P2-065) apply on
  top of these encode paths; no encoder path embeds or strips
  metadata silently before then.

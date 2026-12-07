# verify

Lean 4 proofs over `max-core`'s streaming chunker (`crates/max-core/src/segment/chunk.rs`), translated via Charon and Aeneas.

- `MaxCore/`: Auto-generated Lean translation. Run `./extract` after editing `chunk.rs` and commit the updated output (requires Nix; builds Charon and Aeneas at the revisions pinned in `lakefile.toml`).
- `MaxVerify/`: Hand-written property proofs over `MaxCore`:
  - `Stream.lean`: Streaming input chunk-by-chunk produces the same output as processing the whole string at once.
  - `Appends.lean`: Output buffer grows append-only.
  - `Fences.lean`: Every emitted chunk except the final one closes all open code fences.
  - `Utf8.lean`: Valid UTF-8 input always produces valid UTF-8 chunks regardless of chunk boundaries.
  - `Returns.lean`: Termination and panic-freedom for inputs up to ~`usize::MAX / 2` bytes.
  - `Keeps.lean`: Preserves all input content except `<think>` spans, whitespace, `[split]` markers, and thematic breaks.

CI (`.github/workflows/verify.yml`) checks that `MaxCore/` matches `./extract` and that `lake build` succeeds whenever `chunk.rs` or `verify/` changes.

Run `lake exe cache get` before the first `lake build` to download prebuilt Mathlib artifacts (~7 GB).

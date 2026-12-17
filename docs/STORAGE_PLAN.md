# Storage plan for ~/Desktop/claude (review before acting)

Measured 2026-12-08, read-only (`du`/`lstat` allocated blocks, `git status`, `git check-ignore`,
newest mtime). Nothing below has been executed except the copy-only archive marked **done**.
Disk at measurement: 228 GiB volume, ~28 GiB available, tierstore target ≥ 20 GiB free.

Cloud transfer cost is from measured Drive transfers on this machine (docs/BENCHMARKS.md, "Drive
latency"): uploads ran at roughly 0.5–1 MB/s (plain rclone the same), downloads at 1–4 MB/s, plus
~30 s of fixed metadata round trips per archived file. So 1 GiB is roughly 20–35 min to upload and
5–15 min to restore; 2,000 small files cost ~2,000 × 30 s ≈ 17 h of round trips.

## Recommendation by folder

| Folder | Allocated | What it is | Git | Last change | Recommendation | Restore implication |
|---|---:|---|---|---|---|---|
| mininfer/target | 13.2 GiB | Rust build output (debug+release) | ignored | today (active) | **Regenerate, don't archive.** `cargo clean` (or `tier clean` → quarantine) when you pause mininfer; never upload build output | full rebuild (several minutes, needs network for crates if `.cargo-home` is also cleaned) |
| tierstore/target | 3.7 GiB | this repo's build output | ignored | today (active) | keep while developing; `cargo clean` afterwards | rebuild ~1–2 min |
| mininfer-codex/target | 2.3 GiB | build output of a Codex work copy | ignored | today | regenerate; candidate for `cargo clean` once that work copy is retired | rebuild |
| kvcachex/integrations/candle/target | 2.7 GiB | nested build output (not covered by kvcachex's own ignore of `target/`?) | tracked dir has 26 files; `target` untracked | today | regenerate; `cargo clean` in `integrations/candle` when idle | rebuild |
| kvcachex/target, */.cargo-home (kvcachex 1.1, plumbline 1.0, pulsecut 0.9, mininfer 0.3, tierstore 0.1 GiB) | ~4.1 GiB | build output and per-project crate caches | ignored | varies | regenerate; `.cargo-home` caches are shared crates re-downloaded on demand — safe to clean on idle projects (plumbline, pulsecut) | next build re-downloads crates |
| */.venv, .venv-bench, .mlvenv (nasa 1.5, mininfer-bench 1.2, maaducare-data 1.1, mritrust 1.0 GiB) | 4.8 GiB | Python virtualenvs | ignored / no git | 0–26 d | regenerate only where a lock/requirements file exists; nasa `.venv` (26 d idle) is the best candidate | `pip install -r …` (minutes, network) |
| auditor/frontend | 1.6 GiB | mostly `node_modules` | partly tracked | 20 d | `tier clean` the `node_modules` only | `npm ci` |
| mininfer/models | 2.2 GiB | public GGUF/MLX weights (Llama-3.2-1B Q8, SmolLM2-360M) | **untracked, not ignored** | 7 d | keep local (active benchmarks). If space is needed: archive copy-only, then evict between benchmark sessions. Add `models/` to .gitignore first — tierstore refuses to evict untracked files in a work tree | ~1.3 GiB restore ≈ 6–20 min, or re-download from Hugging Face |
| pulsecut/models/ggml-base.en.bin | 141 MiB | public Whisper model | ignored (`/models/*.bin`) | 21 d | **done: archived copy-only as the pilot real-world item** (local copy kept) | restore ≈ 1–3 min, or re-download |
| nasa-telemetry/models | 0.8 GiB | 2,005 small joblib models (reproducible from code + seeds) | 1 tracked file, rest untracked | 15 d | regenerate rather than archive (2,000 small files cost ~2,000 × per-file round trips; see latency) | re-run training |
| maaducare-data (ubc_lameness 0.6, muzzle 0.6, bcs_ruchay 0.2, models 0.4 GiB) | 3.1 GiB incl. venv | public datasets (zip + extracted) and trained weights | no git | **today (active)** | do not touch while active. Later: archive the source zips (`BeefCattle_Muzzle_database.zip` 614 MiB) copy-only, since they are the hardest to re-obtain | download time as above |
| mritrust/data | 2.7 GiB | MRI datasets + `cache/*.npy` | 22 tracked files, rest untracked | 11 d | **do not upload without explicit authorisation** (medical imaging, even if public). `data/cache/*.npy` (≈1 GiB) is regenerable from raw — clean instead | regenerate cache |
| mritrust/runs | 464 MiB | checkpoints | ignored | 6 d | archive copy-only once results are final; keep `best.pt` local | small downloads |
| pulsecut/demo-output | 244 MiB | generated demo media | ignored | 21 d | regenerate or delete yourself; low value in cloud | re-run demo |

Not candidates: any source tree, `.git`, credentials/config files, uncommitted work (pulsecut has 5
modified source files; kvcachex and mininfer have untracked docs/results), `~/Downloads` content
beyond the existing dry-run plan.

## What gives real space back

Build output and environments, not cloud archival, are where the space is: ~25 GiB of `target/`,
`.cargo-home`, virtualenvs and `node_modules`, all regenerable. These are cleaned (into quarantine,
then purged by you) rather than uploaded, because uploading build output costs far more time than
rebuilding it. Cloud archival is worth it for large, slow-to-reobtain, rarely used files: model
weights and raw dataset zips.

## Suggested next steps (all need you)

1. When mininfer is idle: `cd ~/Desktop/claude/mininfer && cargo clean` (13 GiB).
2. Add narrowly scoped roots only for folders you want tierstore to manage, e.g.
   `tier roots add ~/Desktop/claude/mininfer/models` after adding `models/` to that repo's .gitignore.
3. For each root: `tier scan`, `tier plan`, review, then `tier archive <file>` (copy-only), and only
   later `tier evict` + `tier reclaim --yes` when you actually need the space.

# ctb-rs Technical Plan

## 1. Project scope

`ctb-rs` is a pure Rust rewrite of C++ Cesium Terrain Builder 0.4.1. Its
behavioral reference is the upstream C++ implementation. The project generates
Cesium heightmap-1.0 terrain tiles and provides the `ctb-tile`, `ctb-info`,
`ctb-export`, and `ctb-extents` command-line tools. It does not publish tiles
to a web server.

Implementation and compatibility claims must remain grounded in the current
source, fixtures, and C++ oracle results. Documentation must not imply support
or verification beyond that evidence.

## 2. Documentation and language

The repository's top-level `README.md` is the English entry point. The complete
Chinese translation lives in `README.zh-CN.md`. Both files link to each other
near the title. Keep feature descriptions, command examples, limitations,
version claims, and project status aligned between the two files.

The GitHub repository description is a concise English summary of the same
project scope. It should describe the Rust terrain-tile generator without
claiming unverified compatibility or output formats.

## 3. Documentation work order

1. Record the README language and cross-link requirements here.
2. Add a prioritized documentation task to `TODO.md`.
3. Translate the existing README content into English and move its Chinese
   counterpart to `README.zh-CN.md`, adding reciprocal links.
4. Update the GitHub repository description in English and verify the result.
5. Review both README files for matching scope and links.

## 4. Terrain average reprojection at low zoom

Destination pixels outside the source projection domain are invalid warp
samples. Exclude them from the source window and return the existing zero
fill for pixels with invalid corners. Probe the tile interior when the edge
contains invalid points, and transform scanlines directly when interpolation
anchors are invalid. Keep CRS resolution and forward bounds planning strict.

## 5. Cesium terrain metadata

Expose an optional layer.json writer for completed heightmap tilesets. Use the
grid CRS and the actual tileset plan to describe TMS tile URLs and availability.
Keep tile generation and the existing CLI behavior unchanged. Verify both
supported profiles, missing lower levels and output errors.

## 6. CLI terrain metadata option

Generate layer.json after successful Terrain output by default. The
`--no-layerjson` flag disables this step. GTiff output remains unchanged.
Verify both flag states and their generated files through the CLI.

## 7. Terrain formats and compression

Add quantized-mesh-1.0 alongside the existing heightmap-1.0 output, with
optional gzip and matching layer.json metadata. The desktop defaults to
quantized-mesh and gzip; existing library and CLI heightmap behavior remains
compatible. Quantized mesh needs a geographically located sample grid spanning
the complete tile, independently of the CTB-compatible heightmap sampling
path. Use an error threshold derived from tile ground resolution and retain
shared boundary samples so adjacent meshes have matching edges. Encode the
Cesium header, delta-coded vertices, high-water-mark triangle indices and
edge lists. Preserve TMS paths, profile selection and optional metadata.

Test both formats with and without gzip using an independent decoder, flat
and varying DEMs, adjacent tile edges and multiple zoom levels. Recheck
progress, cancellation, errors and the existing heightmap behavior.

## 8. Desktop mesh sampling at low zoom

Expose the heightmap warp coordinate transform for desktop mesh vertex
sampling. A coordinate outside the projection domain returns NaN for both
ordinates. Other transform errors propagate to the caller. For mesh vertices,
encode invalid warp coordinates as the existing 0 m NoData value without
reading the raster. Continue bilinear sampling for valid coordinates.
Tile bounds, tileset planning and raster reads retain strict error handling.

Verify level 0 and detail mesh elevations from the same EPSG:4545 GeoTIFF
with the WGS84 and Mercator grids. Check that unknown CRS and raster read
errors fail the export, and verify heightmap regression coverage and desktop
export metadata.

## 9. TIFF reader upgrade and large raster verification

Resolve the latest released TIFF reader through Cargo, including any necessary
GeoTIFF reader update. Keep Terrain sampling behavior and the bounded-read path
as implemented. Verify the original Float32 GeoTIFF failure scenario at zoom 4,
or use a comparable raster if the original is unavailable. Exercise the same
window through both the upstream single-buffer and streaming APIs. Run all
Cargo test targets and record the resolved versions and validation results.

### 9.1 Verification

Cargo resolved `geotiff-reader` and `tiff-reader` to 0.12.0. The original test
path was unavailable, so the release CLI was tested against a 26,997 × 22,231
Float32 DSM in EPSG:4545 with 512 × 512 ZSTD tiles and no internal overviews.
Compared with 0.11.1, zooms 0, 4, and 9 produced the same tile paths,
byte-identical decompressed payloads for all 22 tiles, and identical `layer.json`.

Under the default options, a single native-byte window of 2,400,681,228 bytes
still exceeds the 1,073,741,824-byte budget. The new `read_window_chunks` API
read all 600,170,307 samples in 2,332 chunks, with at most 1 MiB of sample data
in a chunk. Terrain generation continues to use its existing bounded reads.
All 135 tests and the formatting check passed.

## 10. Multi-zoom shared single-pass scan for large terrain windows

### 10.1 Problem and scope

For large rasters, low-zoom Terrain tiles compute source windows that exceed
`AVERAGE_READ_BUDGET_BYTES` (64 MiB) and fall back to per-pixel bounded reads.
Because the C++ CTB oracle keeps `hSrcDS` on the base dataset even when
overview coordinates are selected, each low-zoom level re-decodes the entire
base raster when its uncompressed size exceeds the 512 MiB block cache, while
having only 1–42 tiles to feed worker threads.

To improve low-zoom throughput on large GeoTIFF and VRT rasters without
changing Terrain output semantics, batch large-window Terrain tiles across
multiple zoom levels into a shared top-to-bottom strip scan over the source
raster. Keep high-zoom small-window tiles on the existing per-tile worker pool.

### 10.2 Invariants and exactness

1. **Bit-for-bit compatibility:** Every destination heightmap pixel uses the
   same `SamplingLevel`, `overlap_destination_transform`, source window,
   `average_margin`, `compute_average_line_coords_with_transform`, margin gate,
   clipped source rectangle, `compute_weight_y`, `compute_weight`, non-finite
   and `no_data` filtering, incremental weighted average update
   (`total_weight += w; ratio = w / total_weight; value = ratio.mul_add(sample - value, value)`),
   and `round_to_working_type`.
2. **Row-major accumulation order:** Strips advance strictly in increasing
   `src_y` order. Within each strip, active destination pixels consume source
   samples in strictly increasing `(src_y, src_x)` order. Horizontal chunking
   is only permitted when a single full row exceeds the strip read budget, in
   which case the strip height is 1 row, preserving strict row-major order.
3. **Bounded memory:** Both the per-strip read buffer (target 64 MiB, hard cap
   256 MiB, always well below `tiff-reader`'s 1 GiB default decode budget) and
   the in-flight active-pixel accumulator state (capped per batch, e.g. 128 MiB)
   remain bounded regardless of raster dimensions or tile count.
4. **No new Cargo dependencies and no panic-prone `unwrap`:** Use standard
   library threads (`std::thread::scope`) for parallel pixel accumulation and
   rely on `tiff-reader`'s existing block-level `rayon` decode within each
   aligned strip read.
5. **Existing contracts preserved:** `--resume` skips existing files (excluding
   them from the scan while preserving progress counts), atomic writes, child
   masks, `layer.json`, error propagation, and small-raster factory open counts
   remain unchanged.

### 10.3 Interface design

- `RasterSource` (`src/raster.rs`): add two non-breaking defaulted methods:
  - `preferred_block_size(&self, level: &SamplingLevel) -> Option<(u32, u32)>`
    (implemented by `GeoTiffRasterSource` from TIFF tile/strip dimensions and
    forwarded by `CachedRasterSource`) so strip boundaries align to native TIFF
    block rows and avoid cross-strip block re-decoding.
  - `sampling_sample_bytes(&self, level: &SamplingLevel) -> usize` (default 8;
    `GeoTiffRasterSource` returns 2 for `Signed16`, 4 for `Float32`, 8
    otherwise; `CachedRasterSource` returns 8 when caching) so strip budgets
    reflect actual allocated buffer sizes.
- `terrain_sampling` (`src/terrain_sampling.rs`): add crate-internal shared
  scan types and entry points:
  - Tile pre-planning helper that computes a tile's source window and routes
    it as empty (immediate zero heightmap), pooled (existing per-tile path when
    `sample_count <= AVERAGE_READ_BUDGET_BYTES / AVERAGE_SAMPLE_BYTES`), or
    shared-scan eligible.
  - Compact `ActivePixel` state storing only pixels that pass the margin gate
    with non-empty source rectangles (`dst_index`, `[abs_x_min, abs_x_max)`,
    `[abs_y_min, abs_y_max)`, `first_weight_y`, `last_weight_y`,
    `first_x_factor`, `last_x_factor`, `value`, `total_weight`).
  - `execute_shared_average_scan(...)`: packs eligible tiles into state-bounded
    batches (lowest zooms first so full-raster levels share one pass), reads
    block-aligned strips covering only active `x`/`y` spans (skipping uncovered
    strips), dispatches sample-type decoding outside the inner `x` loop,
    accumulates intersecting active pixels in parallel across `worker_count`
    threads, and finalizes each tile as soon as the scan passes its `y_max`.
- `tileset` (`src/tileset.rs`): integrate tile partitioning into both
  `write_heightmap_tileset_with_progress` and
  `write_heightmap_tileset_with_factory`:
  - Process resumed skips first (updating progress), then run small-window
    high-zoom tiles on the existing per-tile worker pool, then run
    large-window low-zoom tiles through `execute_shared_average_scan`.
  - When no large-window tiles are present, keep the exact existing worker loop
    and factory open behavior.

### 10.4 Test and verification strategy

1. Unit tests in `src/terrain_sampling.rs`:
   - Verify bit-for-bit equality against single-tile `sample_heights` across
     `Signed16NativeBytes`, `Float32NativeBytes`, `F64`, declared `NoData`,
     non-finite samples, fractional edge weights, Geodetic and Mercator grids,
     reprojected CRS with projection-domain gaps, overview coordinate metadata,
     single-thread and multi-thread execution, and empty-window tiles.
   - Verify tight strip-budget splits (vertical multi-strip and single-row
     horizontal chunks) and tight active-pixel batch splits preserve exact
     bit-for-bit output.
   - Verify on a recording `RasterSource` that multi-zoom tiles share a single
     pass over each strip and skip strips with no active pixels, and that read
     errors and short buffers propagate cleanly.
2. Tileset and CLI tests (`src/tileset.rs`, `tests/cli.rs`):
   - Verify existing worker, `--resume`, progress, `layer.json`, and factory
     open-count tests continue to pass, plus multi-zoom shared-scan coverage in
     `write_heightmap_tileset_with_progress` and
     `write_heightmap_tileset_with_factory`.
3. Large-raster regression and performance verification:
   - Compare decompressed `.terrain` payloads byte-for-byte and `layer.json`
     against the baseline on 27,000 × 22,000 and 81,000 × 66,000 Float32 tiled
     ZSTD GeoTIFFs, and record wall-clock speedup and peak RSS.

### 10.5 Verification

All 138 tests passed (`112` lib, `1` `ctb-info`, `9` `ctb-tile`, `16` CLI),
including bit-for-bit unit tests across `Float32NativeBytes`,
`Signed16NativeBytes`, `F64`, declared `NoData`, non-finite samples, 1/4
threads, vertical multi-strip splits, horizontal single-row splits, multi-batch
state splits, single-pass strip reuse, and error/short-buffer propagation.

Release CLI benchmarks against the pre-change binary on Float32 512 × 512 ZSTD
BigTIFFs (no internal overviews, 32 threads):

| Raster & range | Baseline | Shared scan | Speedup |
| --- | ---: | ---: | ---: |
| `big.tif` (27,000 × 22,000) z4→z4 | 1.63 s | 1.56 s | 1.05× |
| `big.tif` z8→z0 | 6.06 s | 2.62 s | 2.31× |
| `big.tif` z12→z0 | 8.96 s | 4.72 s | 1.90× |
| `huge.tif` (81,000 × 66,000) z4→z4 | 13.82 s | 12.98 s | 1.06× |
| `huge.tif` z8→z0 | 42.88 s | 21.96 s | 1.95× |
| `huge.tif` z10→z0 | 65.28 s | 22.73 s | 2.87× |
| `huge.tif` z12→z0 | 86.62 s | 45.45 s | 1.91× |

Byte-for-byte verification on z12→z0 (811 decompressed `.terrain` payloads plus
`layer.json`, 812 files total) matched identically on both `big.tif`
(4.94 s, peak RSS ~1.44 GB) and `huge.tif` (41.59 s, peak RSS ~1.71 GB).
Because `huge.tif` z12→z0 exceeds the 128 MiB `ActivePixel` batch budget, it
runs in 2 passes over the 21 GB uncompressed raster (~22 s per pass).

## 11. VRT correctness regressions

Preserve the existing VRT interface and sampling algorithm: use Float32 sampling for Float32 bands (#7), compute destination indices relative to the requested window (#8), and initialize uncovered windows to the declared band NoData or GDAL's default zero (#9). Verify each independently with focused raster window regression tests. For #8, exercise the same multi-source VRT via `GeoTiffRasterSource` wrapped in `CachedRasterSource` with one-pixel blocks, checking a cross-block window twice (cold and cached reads).

### 11.1 Uncovered VRT window review follow-up (#9)

Before allocating output, reject zero-sized or out-of-bounds windows with the existing InvalidRasterWindow error, including nested source requests. Valid uncovered requests still return the declared band background. ComplexSource skips source NoData before scale/offset, including when both the declared value and sample are NaN. Verify direct invalid windows, a nested out-of-bounds source request, and overlapping sources where an uncovered NaN background must not erase a previous valid sample.

### 11.2 Integration of window offsets and NoData (#8, #9)

Preserve request-relative destination coordinates from #8 and the declared background from #9. Verify a nonzero X/Y window containing both a valid sample and uncovered NoData, as well as a fully uncovered nonzero window. Keep source precedence, bounds checking, and cache regression coverage unchanged.

## 12. VRT composition and terrain tile generation fixes

### 12.1 Scope and design

1. **VRT XML & transform validation (`src/vrt.rs`)**: Remove global `trim_text(true)` and decode `Event::GeneralRef` (character references and named XML entities) and `Event::CData` inside `parse_text` before calling `trim()`, preserving internal whitespace around entity references. Reject rotated or sheared VRT `GeoTransform` values (`gt[2] != 0.0 || gt[4] != 0.0`) with `CtbError::UnsupportedRaster`.
2. **Unified projected coverage planning (`src/tileset.rs`, `src/terrain_sampling.rs`)**: Extract `TilesetPlan::plan_with_coverage` so `from_raster`, `from_raster_with_tile_grid`, `write_heightmap_tileset_with_progress`, and `write_heightmap_tileset_with_factory` share the same transformed extent, unclipped resolution calculation, and natural maximum zoom for child masks. Guard `child_mask_for` against `u8` overflow with `checked_add(1)`. Validate `grid.tile_size() >= HEIGHTMAP_TILE_SIZE` in `TerrainSamplePlan::validate_grid_size` before planning or creating output directories.
3. **Heightmap payload validation (`src/terrain.rs`, `src/error.rs`)**: Validate both height count (`4,225`) and water mask length in `validated_payload_size` before quantization, encoding, or creating output files.
4. **CLI overview, docs, and Clippy cleanup (`src/main.rs`, `README*.md`, `src/geotiff.rs`, `src/sampling.rs`, `src/bin/ctb-tile.rs`)**: Replace the placeholder `ctb-rs` entry point with a tool overview (`-h`/`--help`, `-V`/`--version`). Document profile default grid sizes and CLI limitations in English and Chinese, noting Rust 1.88+ for `slice::as_chunks` / `as_chunks_mut`.

### 12.2 Verification

- All 157 tests pass (`cargo test --locked --all-targets`), `cargo fmt --all -- --check` and Clippy with warnings denied pass.
- Copernicus DEM output matches `ecced80` across all 11,391 terrain payloads (zooms 0–14) and `layer.json`.
- Gap reproduction from #9 returns `100, 100, -9999, -9999, 200, 200` for both VRT and GeoTIFF outputs.

## 13. C++ vs Rust performance parity re-verification

### 13.1 Goal and scope

Re-verify roadmap item 3 ("Match the C++ implementation's performance") after
the recent dependency upgrades (P73) and multi-zoom shared single-pass scan
optimization (P74), without changing production code or configuration.

Compare `ctb-rs` Release `ctb-tile` against the reference C++ CTB 0.4.1
(`ahuarte47/cesium-terrain-builder` commit `d9c29b2e3f9fb9d9d639a1bdd81cc3f42685fa1f`)
built from source in Release mode, using both:
1. Recent GitHub Actions `ctb-benchmark` CI runs on the 747 MB Himalayan DEM
   (`-q -c 4 -s 14 -e 1`).
2. Local head-to-head benchmarks on the same machine across representative
   real DEMs in the repository:
   - `tests/Copernicus_DSM_COG_10_N22_00_E108_00_DEM.tif` (WGS84 COG, 49 MB)
   - `demo/himalaya_dem.tif` (WGS84, 18,000 × 14,400, 1.0 GB)
   - `demo/guangxi_8_cities.tif` (EPSG:32648 UTM 48N reprojected, 41,603 × 26,858, 760 MB)

### 13.2 Verification criteria

For each local dataset, record wall-clock elapsed time, user/sys CPU time, peak
RSS, worker count, tile count, and verify that C++ and Rust produce identical
`.terrain` tile sets and decompressed heightmap payloads (pass `--no-layerjson`
for Rust during timing only if needed for strict apples-to-apples comparison,
or measure default behavior and note `layer.json`). Record both CI and local
results in Section 13.3 to decide whether roadmap item 3 is satisfied.

### 13.3 Verification

#### GitHub Actions CI (`ctb-benchmark.yml`)

Runner: `ubuntu-24.04`, 4 workers, 747 MB Himalayan DEM, `-q -c 4 -s 14 -e 1`,
158,728 `.terrain` tiles (C++ CTB 0.4.1 `d9c29b2` Release vs Rust Release):

| Run / Commit | C++ elapsed | C++ maxRSS | Rust elapsed | Rust maxRSS | Rust vs C++ |
| --- | ---: | ---: | ---: | ---: | --- |
| `41497723029` (`f1c6101`, P49 baseline) | 58.22 s | 3,851,748 KiB | 66.68 s | 6,519,988 KiB | 0.87× (slower) |
| `45805401914` (`1194950`, pre-P74) | 46.47 s | 3,840,020 KiB | 37.17 s | 914,508 KiB | 1.25× faster |
| `52211522847` (`3eeb96f`, P74) | 43.67 s | 3,823,048 KiB | 33.47 s | 1,075,056 KiB | 1.30× faster |
| `52212349864` (`8721c3d`) | 60.16 s | 3,785,588 KiB | 48.20 s | 1,062,180 KiB | 1.25× faster |
| `52213609283` (`ecced80`, current `main`) | 59.75 s | 3,827,420 KiB | 46.79 s | 1,141,432 KiB | 1.28× faster |

#### Local head-to-head benchmarks

Environment: 32-core Linux, GCC 16.2.1, CMake 4.5.2, system GDAL 3.13.4
(C++ CTB `d9c29b2` built with upstream `776b603` GDAL 3.13 overview shim),
Rust `ecced80` Release (`ctb-tile` default options including `layer.json`):

| Dataset | Params / Tiles | Workers | C++ elapsed (user / sys / maxRSS) | Rust elapsed (user / sys / maxRSS) | Rust vs C++ | Paths / Payload diffs (vs GDAL 3.13.4) |
| --- | --- | ---: | --- | --- | --- | --- |
| `tests/Copernicus_DSM_COG_10_N22_00_E108_00_DEM.tif` (3600×3600 Float32 DEFLATE COG, WGS84) | `-s 14 -e 0` (11,391) | 4 | 1.90 s (4.79s / 0.70s / 543,532 KiB) | 1.06 s (2.89s / 0.37s / 214,168 KiB) | 1.79× faster | match / 11 |
| `tests/Copernicus_DSM_COG_10_N22_00_E108_00_DEM.tif` | `-s 14 -e 0` (11,391) | 32 | 1.29 s (6.76s / 1.29s / 662,460 KiB) | 0.53 s (5.14s / 0.99s / 281,720 KiB) | 2.44× faster | match / 11 |
| `demo/himalaya_dem.tif` (18000×14400 Float32 tiled, WGS84) | `-s 14 -e 1` (222,671) | 4 | 53.84 s (129.79s / 45.17s / 5,686,256 KiB) | 29.59 s (86.58s / 8.98s / 1,038,380 KiB) | 1.82× faster | match / N/A |
| `demo/himalaya_dem.tif` | `-s 14 -e 1` (222,671) | 32 | 17.81 s (172.61s / 48.37s / 6,857,320 KiB) | 11.32 s (137.06s / 20.27s / 1,752,916 KiB) | 1.57× faster | match / 196 |
| `demo/guangxi_8_cities.tif` (41603×26858 Int16 LZW 1-row strips, EPSG:32648) | `-s 12 -e 0` (11,589) | 4 | 222.86 s (840.72s / 39.27s / 8,621,388 KiB) | 74.10 s (1515.44s / 66.11s / 896,924 KiB)* | 3.01× faster* | match / N/A |
| `demo/guangxi_8_cities.tif` | `-s 12 -e 0` (11,589) | 32 | 52.70 s (1302.09s / 66.51s / 16,000,036 KiB) | 63.08 s (1535.19s / 61.17s / 1,144,632 KiB) | 0.84× (slower by ~20%) | match / 2,244 |

Notes:
- `*` On `demo/guangxi_8_cities.tif` with `-c 4`, Rust's `user` time (1,515.44 s
  over 74.10 s wall time, ~20.5 active cores) reflects `tiff-reader`'s global
  `rayon` pool decoding strips across all host cores regardless of `-c`. The
  32-worker run gives an apples-to-apples full-machine comparison: Rust is
  ~20% slower on this 1-row LZW strip reprojected raster (63.08 s vs 52.70 s)
  while using 14× less peak memory (1.09 GiB vs 15.26 GiB).
- On standard tiled WGS84 DEMs (`Copernicus` COG, `himalaya_dem.tif`, and CI
  747 MB Himalayan DEM), Rust already exceeds C++ CTB performance by
  1.25×–2.44× while using 2.35×–5.48× less peak memory and staying within the
  configured `-c` worker count.
- Local payload differences were measured against system GDAL 3.13.4 rather
  than the fixed GDAL 3.11.4 oracle recorded in `Cpp_diff.md`.

## 14. Performance profiling for single-row LZW strip reprojected DEM

### 14.1 Problem statement

In Section 13.3, `ctb-rs` outperformed C++ CTB 0.4.1 on tiled WGS84 DEMs
(1.25×–2.44× faster), but on `demo/guangxi_8_cities.tif` (41,603 × 26,858,
Int16, LZW, `41603 × 1` single-row strips, `NoData=0`, EPSG:32648 UTM 48N
reprojected to EPSG:4326) at 32 workers (`-s 12 -e 0`, 11,589 tiles):

- C++ CTB: 52.70 s wall, 1,302.09 s user, 66.51 s sys, 15.26 GiB maxRSS
- Rust `ctb-rs`: 63.08 s wall, 1,535.19 s user, 61.17 s sys, 1.09 GiB maxRSS

Additionally, at `-c 4`, Rust consumed 1,515.44 s user CPU in 74.10 s wall
time (~20.5 active cores), indicating `rayon` thread oversubscription beyond
`-c` during strip decoding.

### 14.2 Profiling scope and method

Without modifying production code or Cargo configuration:
1. Measure per-zoom wall time, CPU time, and maxRSS on `demo/guangxi_8_cities.tif`
   from zoom 12 down to zoom 0 (identifying where wall time is spent: high-zoom
   pooled path vs low-zoom shared single-pass scan, and tile routing split).
2. Measure scaling across `-c` worker counts and `RAYON_NUM_THREADS` to isolate
   thread oversubscription, contention, and decode parallelism.
3. Inspect CPU hotspots (via `perf` / `samply` or symbol-level sampling) and
   source-code read/cache/reprojection paths (`src/tileset.rs`,
   `src/terrain_sampling.rs`, `src/raster_geotiff.rs`, `src/cache.rs`,
   `src/geotiff.rs`) to quantify time spent in LZW strip decoding, cache misses/
   redundant strip re-decoding, `proj4rs` coordinate transforms, and pixel
   accumulation.
4. Record quantitative findings and ranked candidate optimization directions
   without altering production code until approved.

### 14.3 Profiling results

Input: `demo/guangxi_8_cities.tif` (`41,603 × 26,858`, Int16, LZW, `41,603 × 1`
single-row strips, 83,206 B uncompressed/strip, 2.235 GB uncompressed,
0.742 GiB / 760 MB on disk, EPSG:32648). Binary: `ctb-rs` `ecced80` Release.

#### Per-zoom breakdown (`-c 32`, default Rayon)

| Zoom range | Path | Tiles | Wall | User CPU | Sys CPU | Eff. cores | Max RSS | `rchar` | Read amp. (`rchar / 0.742 GiB`) | `syscr` |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `z12..z12` | Pooled | 8,614 | 33.81 s | 835.70 s | 36.69 s | 25.8 | 686,516 KiB | 86.12 GiB | 116.0× | 3,117,205 |
| `z11..z11` | Pooled | 2,183 | 16.33 s | 427.57 s | 14.09 s | 27.0 | 761,816 KiB | 43.43 GiB | 58.5× | 1,573,448 |
| `z10..z10` | Pooled | 570 | 8.18 s | 216.49 s | 6.94 s | 27.3 | 995,048 KiB | 21.84 GiB | 29.4× | 789,599 |
| `z9..z9` | Mixed | 150 | 2.17 s | 21.88 s | 1.76 s | 10.9 | 1,114,568 KiB | 2.02 GiB | 2.7× | 75,706 |
| `z8..z8` | Shared scan | 40 | 1.86 s | 8.40 s | 0.79 s | 4.9 | 654,200 KiB | 0.76 GiB | 1.0× | 29,257 |
| `z8..z0` | Shared scan | 72 | 3.77 s | 22.97 s | 0.86 s | 6.3 | 653,564 KiB | 0.76 GiB | 1.0× | 29,280 |
| `z9..z0` | Mixed + Shared | 222 | 6.19 s | 39.52 s | 2.02 s | 6.7 | 1,195,196 KiB | 2.10 GiB | 2.8× | 83,189 |

Note: `z12 + z11 + z10` (pooled path) account for **~95% of wall time**
(58.32 s vs 63.08 s total in Section 13.3) and **~97% of total CPU time**
(1,479.8 s vs 1,535.2 s user CPU), reading **~151.4 GiB** (~204× the file
size) across **5.48M** read syscalls. By contrast, `z8..z0` via P74 shared
single-pass scan reads the file **1.0×** (`0.76 GiB`, 29,280 syscalls) in
3.77 s wall time (8.40 s user CPU for a single full-raster decode at `z8`).

#### Thread & `RAYON_NUM_THREADS` scaling

| Range | `-c` | `RAYON_NUM_THREADS` | Wall | User CPU | Sys CPU | Eff. cores | Max RSS | `rchar` |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `z10..z10` | 4 | 1 | 123.54 s | 125.22 s | 3.03 s | 1.0 | 570,136 KiB | 21.94 GiB |
| `z10..z10` | 16 | 1 | 123.58 s | 125.03 s | 3.51 s | 1.0 | 619,104 KiB | 21.94 GiB |
| `z10..z10` | 4 | 4 | 34.57 s | 134.36 s | 3.89 s | 4.0 | 630,564 KiB | 21.93 GiB |
| `z10..z10` | 4 | 32 | 9.08 s | 214.43 s | 8.28 s | 24.5 | 735,544 KiB | 21.94 GiB |
| `z10..z10` | 32 | 32 | 8.18 s | 216.49 s | 6.94 s | 27.3 | 995,048 KiB | 21.84 GiB |
| `z9..z0` | 4 | 4 | 15.68 s | 31.72 s | 1.07 s | 2.1 | 798,040 KiB | 2.05 GiB |
| `z9..z0` | 32 | 32 | 6.19 s | 39.52 s | 2.02 s | 6.7 | 1,195,196 KiB | 2.10 GiB |

### 14.4 Root-cause analysis

1. **Primary bottleneck (~95% wall time, ~97% CPU): column-major tile order
   thrashes the 512 MiB decoded block cache on single-row strip GeoTIFFs.**
   - `TilesetPlan::from_raster_with_tile_grid` (`src/tileset.rs`) generates
     tiles in column-major order (`for x { for y { ... } }`), and
     `pooled_tiles` executes in that exact order.
   - `GeoTiffRasterSource` configures a 512 MiB shared decoded block cache
     (`GEOTIFF_DECODED_BLOCK_CACHE_BYTES` in `src/geotiff.rs`), which holds
     ~6,452 of the 26,858 single-row strips (24% of the raster height).
   - Each column sweeps all 26,858 rows (2.235 GB), evicting earlier strips
     before the next column starts. Consequently, every pooled zoom re-reads
     and LZW-decodes the entire raster once per tile column:
     - `z10` (~29 columns): 29.4× read amplification
     - `z11` (~58 columns): 58.5× read amplification
     - `z12` (~116 columns): 116.0× read amplification
   - C++ CTB avoided repeated re-decoding on this dataset at 32 workers only
     by growing its process RSS to **15.26 GiB** (14× Rust's 1.09 GiB).
2. **Secondary bottleneck (+71% CPU inflation at 32 threads & `-c`
   oversubscription): global Rayon decoding inside `tiff-reader`.**
   - With `RAYON_NUM_THREADS=1`, both `-c 4` and `-c 16` serialize onto 1.0
     effective core (`123.5 s` wall), proving strip decoding inside
     `tiff-reader` runs on Rayon's global thread pool rather than the caller
     worker thread.
   - Without `RAYON_NUM_THREADS`, `-c 4` still expands to ~24.5–32 cores inside
     `tiff-reader`, explaining Section 13.3's `-c 4` user-CPU anomaly.
   - At `RAYON_NUM_THREADS=32`, total `z10` user CPU rises from 125.2 s to
     216.5 s (+71%) due to nested 32-worker × 32-Rayon contention and cache
     thrashing.
3. **Minor overhead (significant only after fixing #1):**
   - `z9` straddles the `64 MiB / 8` pooled/shared threshold, causing 2.7×
     reads (`2.02 GiB`).
   - Pre-planning (`plan_average_tile` loop in `src/tileset.rs`) runs
     single-threaded across all 11,589 tiles, calling `proj4rs` 84 times per
     tile for UTM reprojection; `on_complete` gzip writes during shared scan
     also run on the coordinator thread.

### 14.5 Ranked candidate optimizations (for approval before code changes)

1. **Row-major execution order for `pooled_tiles` (`src/tileset.rs`) — P0,
   bit-identical output, minimal change.**
   - Keep `TilesetPlan.levels` public ordering unchanged, and sort internal
     `pooled_tiles` by `(Reverse(zoom), Reverse(y), x)` (top-to-bottom row
     order matching raster row indices) or `(Reverse(zoom), y, x)`.
   - On `guangxi_8_cities.tif`, one tile row spans ~380 strips (31 MiB) at
     `z12`, ~760 strips (63 MiB) at `z11`, and ~1,520 strips (126 MiB) at
     `z10` — all fitting comfortably inside the existing 512 MiB cache so all
     ~29–116 tiles in a row share cached strips, cutting read amplification
     from ~204× to ~3× (~1× per pooled zoom) with zero extra memory.
2. **Lower shared-scan routing threshold for wide-strip rasters — P1,
   bit-identical output.**
   - Optionally route borderline strip zooms (e.g. `z9`) or full-width strip
     rasters through P74's shared scan so multiple zooms share a single 1×
     pass instead of 1× per zoom.
3. **Align decode concurrency with `-c` / reduce nested Rayon contention — P2.**
   - Investigate whether `geotiff-reader`/`tiff-reader` exposes per-read or
     thread-pool controls to avoid 32×32 nested oversubscription and honor
     `-c` worker limits.
4. **Parallelize `plan_average_tile` pre-planning and shared-scan gzip
   writes — P3.**
   - Once P0 cuts `z10..z12` from ~58 s down toward single-digit seconds,
     parallelizing `plan_average_tile` and tile finalization removes the
     remaining serial bottleneck on reprojected DEMs.

## 15. Row-major execution order for pooled heightmap tiles

### 15.1 Scope and invariants

Eliminate the ~204× cache-thrashing read amplification identified in Section
14.4 on strip-organized GeoTIFFs by changing only the internal tile execution
order of pooled heightmap tiles in `src/tileset.rs`:

1. **Public `TilesetPlan` unchanged:** `TilesetPlan::from_raster*` and the
   returned `TilesetPlan.levels` retain their exact existing tile lists and
   ordering; `layer.json` output is unchanged.
2. **Bit-for-bit identical output:** Every `.terrain` tile's heightmap samples,
   child mask, atomic write path, and `--resume` skip behavior remain
   identical.
3. **Top-to-bottom row-major order:** Order the internal execution tile queue
   by `(Reverse(zoom), Reverse(y), x)`. Because TMS `y` increases south-to-north
   while north-up GeoTIFF row indices increase north-to-south, descending `y`
   walks raster strips strictly top-to-bottom, and ascending `x` tends to keep
   workers within the same narrow horizontal strip band (without inter-row
   synchronization). On the CLI GeoTIFF path using a shared reader, this is
   expected to improve hit rates in the shared 512 MiB decoded block cache;
   VRT inputs and per-worker `open` factories maintain independent caches.
4. **Small-raster and shared-scan contracts preserved:** Small-raster factory
   open counts (`1 + worker_count`) and P74 shared-scan batching (`(zoom,
   y_min, x_min)`) remain unchanged. No new dependencies and no `unwrap()`.

### 15.2 Interface and implementation design

- Add a private helper `order_pooled_tiles_row_major(tiles: &mut [TileCoord])`
  in `src/tileset.rs` sorting by `(Reverse(tile.zoom), Reverse(tile.y), tile.x)`.
- Apply it to the internal `tiles` execution vector in both
  `write_heightmap_tileset_with_progress` and
  `write_heightmap_tileset_with_factory` (without mutating `plan.levels`).

### 15.3 Test and verification strategy

1. Unit tests in `src/tileset.rs`:
   - Verify `order_pooled_tiles_row_major` sorts by `zoom` descending, `y`
     descending, and `x` ascending.
   - Verify `write_heightmap_tileset_with_progress` (`worker_count = 1`)
     delivers `TileWriteProgress` in row-major top-to-bottom order while the
     returned `TilesetPlan` preserves its existing column-major ordering.
   - Verify on a cached strip-like `RasterSource` (where cache holds one tile
     row of blocks but not a full column) that `write_heightmap_tileset_with_factory`
     avoids per-column re-reads.
2. Full test & format gate: `cargo fmt --all -- --check` and `cargo test`.
3. Regression & benchmark verification:
   - Compare decompressed `.terrain` payloads byte-for-byte and `layer.json`
     against the pre-change `ecced80` Release binary on `demo/guangxi_8_cities.tif`
     (`-s 12 -e 0`, 11,589 tiles).
   - Measure before/after wall time, user/sys CPU, maxRSS, `rchar`, and `syscr`
     on `demo/guangxi_8_cities.tif` (`-s 12 -e 0`, `-c 4` and `-c 32`, plus
     per-zoom breakdown), and check for zero regression on `demo/himalaya_dem.tif`
     (`-s 14 -e 1`, `-c 32`) and `tests/Copernicus_DSM_COG_10_N22_00_E108_00_DEM.tif`
     (`-s 14 -e 0`, `-c 32`).

### 15.4 Verification

`cargo fmt --all -- --check` and all 141 tests passed (`115` lib including 3
new row-major ordering & strip-cache unit tests, `1` `ctb-info`, `9`
`ctb-tile`, `16` CLI).

#### Byte-for-byte equivalence & head-to-head benchmark (`demo/guangxi_8_cities.tif`, `-s 12 -e 0`, 11,589 tiles)

| Build / Mode | Wall | User CPU | Sys CPU | Max RSS | `rchar` | `syscr` | Payload diffs / `layer.json` |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| Baseline `ecced80` (`-c 32`) | 78.33 s (P75: 63.08 s) | 1,549.14 s | 65.54 s | 1,157,820 KiB | 153.60 GiB | 5,565,508 | baseline |
| P0 Row-major (`-c 32`) | **29.95 s** (2.62× faster) | **123.69 s** (-92%) | 35.14 s | 1,334,032 KiB | **3.85 GiB** (-97.5%) | **139,128** (-97.5%) | **0 / identical** |
| P0 Row-major (`-c 4`, default Rayon) | 34.66 s (vs C++ 222.86 s) | 112.58 s | 34.88 s | 894,012 KiB | 3.83 GiB | 138,564 | — |
| P0 Row-major (`-c 4`, `RAYON_NUM_THREADS=4`) | **29.41 s** | **72.43 s** | **8.31 s** | 846,976 KiB | 3.75 GiB | 135,494 | — |
| Reference C++ CTB 0.4.1 (`-c 32`, Section 13.3) | 52.70 s | 1,302.09 s | 66.51 s | 16,000,036 KiB | — | — | — |

Per-zoom read amplification on `demo/guangxi_8_cities.tif` (`-c 32`, file size 0.742 GiB):
- `z12` (8,614 tiles): `rchar` `86.12 GiB (116.0×)` → **`0.77 GiB (1.04×)`**; wall `33.81 s` → **`10.01 s`**; user `835.70 s` → **`38.73 s`**
- `z11` (2,183 tiles): `rchar` `43.43 GiB (58.5×)` → **`0.76 GiB (1.02×)`**; wall `16.33 s` → **`6.11 s`**; user `427.57 s` → **`24.60 s`**
- `z10` (570 tiles): `rchar` `21.84 GiB (29.4×)` → **`0.74 GiB (1.00×)`**; wall `8.18 s` → **`3.31 s`**; user `216.49 s` → **`18.14 s`**

#### Regression check on tiled WGS84 DEMs

| Dataset & args | Baseline wall (maxRSS) | P0 Row-major wall (maxRSS) | C++ CTB (Section 13.3) |
| --- | ---: | ---: | ---: |
| `Copernicus` `-s 14 -e 0 -c 4` (11,391 tiles) | 1.05 s (221,400 KiB) | **1.05 s** (191,900 KiB) | 1.90 s (543,532 KiB) |
| `Copernicus` `-s 14 -e 0 -c 32` (11,391 tiles) | 0.49 s (320,764 KiB) | **0.45 s** (319,524 KiB) | 1.29 s (662,460 KiB) |
| `himalaya_dem.tif` `-s 14 -e 1 -c 4` (222,671 tiles) | 29.15 s (1,141,608 KiB) | **28.47 s** (1,088,580 KiB) | 53.84 s (5,686,256 KiB) |
| `himalaya_dem.tif` `-s 14 -e 1 -c 32` (222,671 tiles) | 10.17 s (1,751,396 KiB) | **9.01 s** (1,736,148 KiB) | 17.81 s (6,857,320 KiB) |

Note: On `demo/guangxi_8_cities.tif`, `-c 4` with `RAYON_NUM_THREADS=4`
(29.41 s, 8.31 s sys) slightly beats `-c 32` (29.95 s, 35.14 s sys), confirming
Section 14.4's secondary finding that nested 32-worker × 32-Rayon lock/spin
contention remains available for future P2/P3 tuning if needed. Across all
tested CI and local datasets, `ctb-rs` now outperforms C++ CTB 0.4.1 by
**1.25×–7.58×** (or **1.25×–6.43×** with default Rayon) with **2.07×–12× lower peak RSS**.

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

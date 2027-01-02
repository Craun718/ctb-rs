use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use crate::{
    CtbError,
    grid::{Bounds, GlobalGeodeticGrid, TileCoord, TileGrid},
    raster::{Crs, RasterMetadata, RasterSource, transform_bounds},
    sampling::ResamplingMethod,
    terrain::{ChildMask, HeightmapTerrain},
    terrain_sampling::{
        PlannedAverageTile, SharedScanOptions, TerrainSamplePlan, execute_shared_average_scan,
        may_exceed_average_budget, plan_average_tile,
    },
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TilesetLevel {
    pub zoom: u8,
    pub tiles: Vec<TileCoord>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TilesetPlan {
    pub max_zoom: u8,
    pub levels: Vec<TilesetLevel>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeightmapTilesetOptions {
    pub resume: bool,
    pub start_zoom: Option<u8>,
    pub end_zoom: Option<u8>,
    pub resampling: ResamplingMethod,
    /// Number of workers consuming the ordered tile queue. Zero is normalized
    /// to one for library callers; the CLI applies CTB's CPU-count default.
    pub worker_count: usize,
}

impl Default for HeightmapTilesetOptions {
    fn default() -> Self {
        Self {
            resume: false,
            start_zoom: None,
            end_zoom: None,
            resampling: ResamplingMethod::Average,
            worker_count: 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileWriteProgress {
    pub tile: TileCoord,
    pub completed: usize,
    pub total: usize,
}

/// Write Cesium heightmap metadata for a completed TMS tileset.
pub fn write_layer_json(
    output_directory: impl AsRef<Path>,
    grid: &dyn TileGrid,
    plan: &TilesetPlan,
) -> Result<(), CtbError> {
    let projection = match grid.crs() {
        Crs::Epsg4326 => "EPSG:4326",
        Crs::Epsg3857 => "EPSG:3857",
        crs => return Err(CtbError::UnsupportedCrs(format!("{crs:?}"))),
    };
    let mut available = vec![Vec::new(); usize::from(plan.max_zoom) + 1];
    for level in &plan.levels {
        let ranges = available
            .get_mut(usize::from(level.zoom))
            .ok_or_else(|| CtbError::TilesetIo("tileset level exceeds its maximum zoom".into()))?;
        let tiles = level.tiles.iter().copied().collect::<BTreeSet<_>>();
        let mut runs: Vec<(u32, u32, u32, u32)> = Vec::new();
        for tile in tiles {
            if tile.zoom != level.zoom {
                return Err(CtbError::TilesetIo("invalid tile in tileset plan".into()));
            }
            if tile.x >= grid.tiles_x(level.zoom)? || tile.y >= grid.tiles_y(level.zoom)? {
                continue;
            }
            if let Some(last) = runs.last_mut()
                && last.0 == tile.x
                && last.3.checked_add(1) == Some(tile.y)
            {
                last.3 = tile.y;
            } else {
                runs.push((tile.x, tile.x, tile.y, tile.y));
            }
        }
        let mut rectangles: Vec<(u32, u32, u32, u32)> = Vec::new();
        let mut latest: BTreeMap<(u32, u32), usize> = BTreeMap::new();
        for (start_x, end_x, start_y, end_y) in runs {
            if let Some(&index) = latest.get(&(start_y, end_y))
                && let Some(rectangle) = rectangles.get_mut(index)
                && rectangle.1.checked_add(1) == Some(start_x)
            {
                rectangle.1 = end_x;
            } else {
                latest.insert((start_y, end_y), rectangles.len());
                rectangles.push((start_x, end_x, start_y, end_y));
            }
        }
        ranges.extend(
            rectangles
                .into_iter()
                .map(|(start_x, end_x, start_y, end_y)| {
                    serde_json::json!({
                        "startX": start_x, "endX": end_x, "startY": start_y, "endY": end_y
                    })
                }),
        );
    }
    let layer = serde_json::json!({
        "tilejson": "2.1.0", "format": "heightmap-1.0", "version": "1.0.0",
        "scheme": "tms", "projection": projection, "tiles": ["{z}/{x}/{y}.terrain"],
        "maxzoom": plan.max_zoom, "available": available
    });
    let path = output_directory.as_ref().join("layer.json");
    let file = fs::File::create(&path)
        .map_err(|error| CtbError::TilesetIo(format!("{}: {error}", path.display())))?;
    serde_json::to_writer_pretty(file, &layer)
        .map_err(|error| CtbError::TilesetIo(format!("{}: {error}", path.display())))?;
    Ok(())
}

impl TilesetPlan {
    pub fn from_raster(
        metadata: &RasterMetadata,
        grid: GlobalGeodeticGrid,
    ) -> Result<Self, CtbError> {
        Self::from_raster_with_zoom_range(metadata, grid, None, None)
    }

    pub fn from_raster_with_zoom_range(
        metadata: &RasterMetadata,
        grid: GlobalGeodeticGrid,
        start_zoom: Option<u8>,
        end_zoom: Option<u8>,
    ) -> Result<Self, CtbError> {
        Self::from_raster_with_tile_grid(metadata, &grid, start_zoom, end_zoom)
    }

    /// Plan RasterTiler coverage against any built-in CTB Grid profile,
    /// transforming the source bounds through the supported CRS registry.
    pub fn from_raster_with_tile_grid(
        metadata: &RasterMetadata,
        grid: &dyn TileGrid,
        start_zoom: Option<u8>,
        end_zoom: Option<u8>,
    ) -> Result<Self, CtbError> {
        let (plan, _, _) = Self::plan_with_coverage(metadata, grid, start_zoom, end_zoom)?;
        Ok(plan)
    }

    /// CTB uses the full transformed extent and natural maximum zoom for
    /// child masks, independently of clipping and the requested output levels.
    fn plan_with_coverage(
        metadata: &RasterMetadata,
        grid: &dyn TileGrid,
        start_zoom: Option<u8>,
        end_zoom: Option<u8>,
    ) -> Result<(Self, Bounds, u8), CtbError> {
        let native_bounds = metadata.transform.bounds(metadata.width, metadata.height)?;
        let grid_crs = grid.crs();
        let source_bounds = transform_bounds(native_bounds, &metadata.crs, &grid_crs)?;
        let bounds = source_bounds
            .intersection(grid_bounds(grid)?)
            .ok_or(CtbError::RasterOutsideGrid)?;
        let source_resolution = if metadata.crs == grid_crs {
            metadata.transform.pixel_width.abs()
        } else {
            source_bounds.width() / f64::from(metadata.width)
        };
        let available_maximum = grid.zoom_for_resolution(source_resolution)?;
        let max_zoom = start_zoom.unwrap_or(available_maximum);
        let min_zoom = end_zoom.unwrap_or(0);
        if max_zoom > available_maximum || min_zoom > max_zoom {
            return Err(CtbError::InvalidZoomRange {
                start: max_zoom,
                end: min_zoom,
                maximum: available_maximum,
            });
        }
        let mut levels = Vec::with_capacity(usize::from(max_zoom - min_zoom) + 1);
        for zoom in min_zoom..=max_zoom {
            let lower_left = grid.coordinate_to_tile(bounds.min_x, bounds.min_y, zoom)?;
            let upper_right = grid.coordinate_to_tile(bounds.max_x, bounds.max_y, zoom)?;
            let mut tiles = Vec::new();
            for x in lower_left.x..=upper_right.x {
                for y in lower_left.y..=upper_right.y {
                    tiles.push(TileCoord { zoom, x, y });
                }
            }
            levels.push(TilesetLevel { zoom, tiles });
        }
        Ok((Self { max_zoom, levels }, source_bounds, available_maximum))
    }

    pub fn child_mask_for(&self, parent: TileCoord) -> ChildMask {
        let Some(child_zoom) = parent.zoom.checked_add(1) else {
            return ChildMask::empty();
        };
        let Some(child_level) = self.levels.iter().find(|level| level.zoom == child_zoom) else {
            return ChildMask::empty();
        };
        let children = child_level.tiles.iter().copied().collect::<BTreeSet<_>>();
        child_mask_from_tiles(parent, &children)
    }
}

fn grid_bounds(grid: &dyn TileGrid) -> Result<crate::grid::Bounds, CtbError> {
    let last_x = grid.tiles_x(0)?.saturating_sub(1);
    let last_y = grid.tiles_y(0)?.saturating_sub(1);
    let lower = grid.tile_bounds(TileCoord {
        zoom: 0,
        x: 0,
        y: 0,
    })?;
    let upper = grid.tile_bounds(TileCoord {
        zoom: 0,
        x: last_x,
        y: last_y,
    })?;
    let computed = crate::grid::Bounds::new(
        lower.min_x.min(upper.min_x),
        lower.min_y.min(upper.min_y),
        lower.max_x.max(upper.max_x),
        lower.max_y.max(upper.max_y),
    )?;
    if grid.crs() == Crs::Epsg4326 {
        return computed
            .intersection(GlobalGeodeticGrid::WORLD_BOUNDS)
            .ok_or(CtbError::RasterOutsideGrid);
    }
    Ok(computed)
}

/// Match the C++ TerrainTiler::createTile child mask computation: check
/// whether the dataset bounds (in grid CRS) strictly overlap each quadrant
/// of the tile bounds.  C++ `Bounds::overlaps` uses strict `<`, so bounds
/// that merely touch at an edge do not count as overlapping.
fn terrain_child_mask(
    source_bounds: Bounds,
    grid: &dyn TileGrid,
    tile: TileCoord,
    max_zoom: u8,
) -> Result<ChildMask, CtbError> {
    if tile.zoom >= max_zoom {
        return Ok(ChildMask::empty());
    }
    let tile_bounds = grid.tile_bounds(tile)?;
    if !strict_overlaps(source_bounds, tile_bounds) {
        return Ok(ChildMask::empty());
    }
    let mid_x = (tile_bounds.min_x + tile_bounds.max_x) / 2.0;
    let mid_y = (tile_bounds.min_y + tile_bounds.max_y) / 2.0;
    let mut mask = ChildMask::empty();
    if strict_overlaps(
        source_bounds,
        Bounds::new(tile_bounds.min_x, tile_bounds.min_y, mid_x, mid_y)?,
    ) {
        mask.set(ChildMask::SOUTH_WEST, true);
    }
    if strict_overlaps(
        source_bounds,
        Bounds::new(mid_x, tile_bounds.min_y, tile_bounds.max_x, mid_y)?,
    ) {
        mask.set(ChildMask::SOUTH_EAST, true);
    }
    if strict_overlaps(
        source_bounds,
        Bounds::new(tile_bounds.min_x, mid_y, mid_x, tile_bounds.max_y)?,
    ) {
        mask.set(ChildMask::NORTH_WEST, true);
    }
    if strict_overlaps(
        source_bounds,
        Bounds::new(mid_x, mid_y, tile_bounds.max_x, tile_bounds.max_y)?,
    ) {
        mask.set(ChildMask::NORTH_EAST, true);
    }
    Ok(mask)
}

/// C++ `Bounds::overlaps` semantics: strict `<` on all four comparisons.
fn strict_overlaps(a: Bounds, b: Bounds) -> bool {
    a.min_x < b.max_x && b.min_x < a.max_x && a.min_y < b.max_y && b.min_y < a.max_y
}

fn order_pooled_tiles_row_major(tiles: &mut [TileCoord]) {
    tiles.sort_by_key(|tile| {
        (
            std::cmp::Reverse(tile.zoom),
            std::cmp::Reverse(tile.y),
            tile.x,
        )
    });
}

fn prepare_terrain_directories(
    output_directory: &Path,
    tiles: &[TileCoord],
) -> Result<(), CtbError> {
    let mut directories = BTreeSet::new();
    for tile in tiles {
        if let Some(parent) = terrain_path(output_directory, *tile).parent() {
            directories.insert(parent.to_path_buf());
        }
    }
    for directory in directories {
        fs::create_dir_all(&directory).map_err(|error| CtbError::TilesetIo(error.to_string()))?;
    }
    Ok(())
}

/// Write CTB heightmap terrain tiles, processing child levels before parents.
pub fn write_heightmap_tileset(
    source: &dyn RasterSource,
    grid: GlobalGeodeticGrid,
    output_directory: impl AsRef<Path>,
    resume: bool,
) -> Result<TilesetPlan, CtbError> {
    write_heightmap_tileset_with_options(
        source,
        grid,
        output_directory,
        HeightmapTilesetOptions {
            resume,
            ..HeightmapTilesetOptions::default()
        },
    )
}

/// Write CTB heightmap terrain tiles with an explicit CTB-compatible subset of options.
pub fn write_heightmap_tileset_with_options(
    source: &dyn RasterSource,
    grid: GlobalGeodeticGrid,
    output_directory: impl AsRef<Path>,
    options: HeightmapTilesetOptions,
) -> Result<TilesetPlan, CtbError> {
    write_heightmap_tileset_with_progress(source, grid, output_directory, options, None)
}

/// Write CTB heightmap terrain tiles through an ordered shared work queue.
///
/// `progress` is invoked from the worker that completed each planned tile,
/// including tiles skipped by `resume`, matching CTB's post-iteration progress
/// position. The callback must therefore be thread-safe.
pub fn write_heightmap_tileset_with_progress(
    source: &dyn RasterSource,
    grid: GlobalGeodeticGrid,
    output_directory: impl AsRef<Path>,
    options: HeightmapTilesetOptions,
    progress: Option<&(dyn Fn(TileWriteProgress) + Sync)>,
) -> Result<TilesetPlan, CtbError> {
    TerrainSamplePlan::validate_grid_size(grid.tile_size())?;
    let metadata = source.metadata();
    let (plan, source_bounds, max_zoom) =
        TilesetPlan::plan_with_coverage(metadata, &grid, options.start_zoom, options.end_zoom)?;
    let output_directory = output_directory.as_ref();
    let mut tiles = plan
        .levels
        .iter()
        .rev()
        .flat_map(|level| level.tiles.iter().copied())
        .collect::<Vec<_>>();
    order_pooled_tiles_row_major(&mut tiles);
    prepare_terrain_directories(output_directory, &tiles)?;
    let total = tiles.len();
    let worker_count = options.worker_count.max(1).min(total.max(1));
    let completed = AtomicUsize::new(0);

    if !may_exceed_average_budget(metadata.width, metadata.height) {
        return run_pooled_tiles_with_source(
            source,
            &grid,
            source_bounds,
            max_zoom,
            output_directory,
            &tiles,
            options.resume,
            worker_count,
            &completed,
            total,
            progress,
            plan,
        );
    }

    let mut pooled_tiles = Vec::new();
    let mut shared_tiles = Vec::new();
    let mut empty_tiles = Vec::new();
    for (key, &tile) in tiles.iter().enumerate() {
        let path = terrain_path(output_directory, tile);
        if options.resume && path.exists() {
            let finished = completed.fetch_add(1, Ordering::Relaxed) + 1;
            if let Some(progress) = progress {
                progress(TileWriteProgress {
                    tile,
                    completed: finished,
                    total,
                });
            }
            continue;
        }
        let sample_plan = TerrainSamplePlan::new(grid, tile)?;
        match plan_average_tile(sample_plan, source, key)? {
            PlannedAverageTile::Empty => empty_tiles.push(tile),
            PlannedAverageTile::Pooled => pooled_tiles.push(tile),
            PlannedAverageTile::Shared(shared) => shared_tiles.push(shared),
        }
    }

    for tile in empty_tiles {
        let heights = vec![0.0; crate::terrain::HEIGHTMAP_SAMPLE_COUNT];
        let path = terrain_path(output_directory, tile);
        write_sampled_tile(source_bounds, &grid, tile, max_zoom, &heights, &path)?;
        let finished = completed.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some(progress) = progress {
            progress(TileWriteProgress {
                tile,
                completed: finished,
                total,
            });
        }
    }

    if !pooled_tiles.is_empty() {
        run_pooled_tiles_with_source(
            source,
            &grid,
            source_bounds,
            max_zoom,
            output_directory,
            &pooled_tiles,
            options.resume,
            worker_count.min(pooled_tiles.len()),
            &completed,
            total,
            progress,
            plan.clone(),
        )?;
    }

    if !shared_tiles.is_empty() {
        shared_tiles.sort_by_key(|shared| (tiles[shared.key].zoom, shared.y_min(), shared.x_min()));
        execute_shared_average_scan(
            source,
            shared_tiles,
            SharedScanOptions::with_workers(worker_count),
            |key, heights| {
                let tile = tiles[key];
                let path = terrain_path(output_directory, tile);
                write_sampled_tile(source_bounds, &grid, tile, max_zoom, &heights, &path)?;
                let finished = completed.fetch_add(1, Ordering::Relaxed) + 1;
                if let Some(progress) = progress {
                    progress(TileWriteProgress {
                        tile,
                        completed: finished,
                        total,
                    });
                }
                Ok(())
            },
        )?;
    }

    Ok(plan)
}

#[allow(clippy::too_many_arguments)]
fn run_pooled_tiles_with_source(
    source: &dyn RasterSource,
    grid: &dyn TileGrid,
    source_bounds: Bounds,
    max_zoom: u8,
    output_directory: &Path,
    tiles: &[TileCoord],
    resume: bool,
    worker_count: usize,
    completed: &AtomicUsize,
    total: usize,
    progress: Option<&(dyn Fn(TileWriteProgress) + Sync)>,
    plan: TilesetPlan,
) -> Result<TilesetPlan, CtbError> {
    let next_index = AtomicUsize::new(0);
    let first_error = Mutex::new(None::<CtbError>);

    std::thread::scope(|scope| {
        for _ in 0..worker_count.max(1).min(tiles.len().max(1)) {
            scope.spawn(|| {
                loop {
                    if first_error.lock().is_ok_and(|error| error.is_some()) {
                        return;
                    }
                    let index = next_index.fetch_add(1, Ordering::Relaxed);
                    let Some(tile) = tiles.get(index).copied() else {
                        return;
                    };
                    let path = terrain_path(output_directory, tile);
                    let outcome = if resume && path.exists() {
                        Ok(())
                    } else {
                        TerrainSamplePlan::from_grid(grid, tile)
                            .and_then(|sample_plan| {
                                sample_plan.sample_heights(source, ResamplingMethod::Average)
                            })
                            .and_then(|heights| {
                                write_sampled_tile(
                                    source_bounds,
                                    grid,
                                    tile,
                                    max_zoom,
                                    &heights,
                                    &path,
                                )
                            })
                    };
                    if let Err(error) = outcome {
                        if let Ok(mut slot) = first_error.lock()
                            && slot.is_none()
                        {
                            *slot = Some(error);
                        }
                        return;
                    }
                    let finished = completed.fetch_add(1, Ordering::Relaxed) + 1;
                    if let Some(progress) = progress {
                        progress(TileWriteProgress {
                            tile,
                            completed: finished,
                            total,
                        });
                    }
                }
            });
        }
    });
    if let Ok(mut slot) = first_error.lock()
        && let Some(error) = slot.take()
    {
        return Err(error);
    }
    Ok(plan)
}

fn write_sampled_tile(
    source_bounds: Bounds,
    grid: &dyn TileGrid,
    tile: TileCoord,
    max_zoom: u8,
    heights: &[f64],
    path: &Path,
) -> Result<(), CtbError> {
    let child_mask = terrain_child_mask(source_bounds, grid, tile, max_zoom)?;
    let terrain = HeightmapTerrain::from_sampled_meters(heights, child_mask)?;
    write_terrain_atomically(&terrain, path)
}

/// Write tiles through a factory that opens an independent source per worker.
///
/// This is the CLI-facing counterpart of the shared-source API. It mirrors
/// original CTB, whose worker threads each call `GDALOpen` for the input.
pub fn write_heightmap_tileset_with_factory(
    source_factory: &(dyn Fn() -> Result<Box<dyn RasterSource>, CtbError> + Sync),
    grid: &dyn TileGrid,
    output_directory: impl AsRef<Path>,
    options: HeightmapTilesetOptions,
    progress: Option<&(dyn Fn(TileWriteProgress) + Sync)>,
) -> Result<TilesetPlan, CtbError> {
    TerrainSamplePlan::validate_grid_size(grid.tile_size())?;
    let metadata_source = source_factory()?;
    let source_metadata = metadata_source.metadata();
    let (plan, source_bounds, max_zoom) = TilesetPlan::plan_with_coverage(
        source_metadata,
        grid,
        options.start_zoom,
        options.end_zoom,
    )?;
    let large_raster = may_exceed_average_budget(source_metadata.width, source_metadata.height);
    let output_directory = output_directory.as_ref();
    let mut tiles = plan
        .levels
        .iter()
        .rev()
        .flat_map(|level| level.tiles.iter().copied())
        .collect::<Vec<_>>();
    order_pooled_tiles_row_major(&mut tiles);
    prepare_terrain_directories(output_directory, &tiles)?;
    let completed = AtomicUsize::new(0);
    let total = tiles.len();
    let worker_count = options.worker_count.max(1).min(total.max(1));

    let (pooled_tiles, shared_tiles, kept_source) = if large_raster {
        let mut pooled_tiles = Vec::new();
        let mut shared_tiles = Vec::new();
        let mut empty_tiles = Vec::new();
        for (key, &tile) in tiles.iter().enumerate() {
            let path = terrain_path(output_directory, tile);
            if options.resume && path.exists() {
                let finished = completed.fetch_add(1, Ordering::Relaxed) + 1;
                if let Some(progress) = progress {
                    progress(TileWriteProgress {
                        tile,
                        completed: finished,
                        total,
                    });
                }
                continue;
            }
            let sample_plan = TerrainSamplePlan::from_grid(grid, tile)?;
            match plan_average_tile(sample_plan, metadata_source.as_ref(), key)? {
                PlannedAverageTile::Empty => empty_tiles.push(tile),
                PlannedAverageTile::Pooled => pooled_tiles.push(tile),
                PlannedAverageTile::Shared(shared) => shared_tiles.push(shared),
            }
        }
        for tile in empty_tiles {
            let heights = vec![0.0; crate::terrain::HEIGHTMAP_SAMPLE_COUNT];
            let path = terrain_path(output_directory, tile);
            write_sampled_tile(source_bounds, grid, tile, max_zoom, &heights, &path)?;
            let finished = completed.fetch_add(1, Ordering::Relaxed) + 1;
            if let Some(progress) = progress {
                progress(TileWriteProgress {
                    tile,
                    completed: finished,
                    total,
                });
            }
        }
        if shared_tiles.is_empty() {
            drop(metadata_source);
            (pooled_tiles, shared_tiles, None)
        } else {
            (pooled_tiles, shared_tiles, Some(metadata_source))
        }
    } else {
        drop(metadata_source);
        (tiles.clone(), Vec::new(), None)
    };

    if !pooled_tiles.is_empty() {
        let next_index = AtomicUsize::new(0);
        let first_error = Mutex::new(None::<CtbError>);
        let pooled_workers = worker_count.min(pooled_tiles.len());

        std::thread::scope(|scope| {
            for _ in 0..pooled_workers {
                scope.spawn(|| {
                    let source = match source_factory() {
                        Ok(source) => source,
                        Err(error) => {
                            if let Ok(mut slot) = first_error.lock()
                                && slot.is_none()
                            {
                                *slot = Some(error);
                            }
                            return;
                        }
                    };
                    loop {
                        if first_error.lock().is_ok_and(|error| error.is_some()) {
                            return;
                        }
                        let index = next_index.fetch_add(1, Ordering::Relaxed);
                        let Some(tile) = pooled_tiles.get(index).copied() else {
                            return;
                        };
                        let path = terrain_path(output_directory, tile);
                        let outcome = if options.resume && path.exists() {
                            Ok(())
                        } else {
                            TerrainSamplePlan::from_grid(grid, tile)
                                .and_then(|sample_plan| {
                                    sample_plan
                                        .sample_heights(source.as_ref(), ResamplingMethod::Average)
                                })
                                .and_then(|heights| {
                                    write_sampled_tile(
                                        source_bounds,
                                        grid,
                                        tile,
                                        max_zoom,
                                        &heights,
                                        &path,
                                    )
                                })
                        };
                        if let Err(error) = outcome {
                            if let Ok(mut slot) = first_error.lock()
                                && slot.is_none()
                            {
                                *slot = Some(error);
                            }
                            return;
                        }
                        let finished = completed.fetch_add(1, Ordering::Relaxed) + 1;
                        if let Some(progress) = progress {
                            progress(TileWriteProgress {
                                tile,
                                completed: finished,
                                total,
                            });
                        }
                    }
                });
            }
        });
        if let Ok(mut slot) = first_error.lock()
            && let Some(error) = slot.take()
        {
            return Err(error);
        }
    }

    if let Some(scan_source) = kept_source {
        let mut shared_tiles = shared_tiles;
        shared_tiles.sort_by_key(|shared| (tiles[shared.key].zoom, shared.y_min(), shared.x_min()));
        execute_shared_average_scan(
            scan_source.as_ref(),
            shared_tiles,
            SharedScanOptions::with_workers(worker_count),
            |key, heights| {
                let tile = tiles[key];
                let path = terrain_path(output_directory, tile);
                write_sampled_tile(source_bounds, grid, tile, max_zoom, &heights, &path)?;
                let finished = completed.fetch_add(1, Ordering::Relaxed) + 1;
                if let Some(progress) = progress {
                    progress(TileWriteProgress {
                        tile,
                        completed: finished,
                        total,
                    });
                }
                Ok(())
            },
        )?;
    }

    Ok(plan)
}

pub fn terrain_path(output_directory: impl AsRef<Path>, tile: TileCoord) -> PathBuf {
    output_directory
        .as_ref()
        .join(tile.zoom.to_string())
        .join(tile.x.to_string())
        .join(format!("{}.terrain", tile.y))
}

fn child_mask_from_tiles(parent: TileCoord, children: &BTreeSet<TileCoord>) -> ChildMask {
    let mut mask = ChildMask::empty();
    set_child_if_present(&mut mask, children, parent, 0, 0, ChildMask::SOUTH_WEST);
    set_child_if_present(&mut mask, children, parent, 1, 0, ChildMask::SOUTH_EAST);
    set_child_if_present(&mut mask, children, parent, 0, 1, ChildMask::NORTH_WEST);
    set_child_if_present(&mut mask, children, parent, 1, 1, ChildMask::NORTH_EAST);
    mask
}

fn write_terrain_atomically(terrain: &HeightmapTerrain, path: &Path) -> Result<(), CtbError> {
    let parent = path.parent().ok_or_else(|| {
        CtbError::TilesetIo(format!(
            "terrain path {} has no parent directory",
            path.display()
        ))
    })?;
    let filename = path.file_name().ok_or_else(|| {
        CtbError::TilesetIo(format!("terrain path {} has no filename", path.display()))
    })?;
    let temporary = parent.join(format!(
        ".{}-{}.tmp",
        filename.to_string_lossy(),
        std::process::id()
    ));
    if let Err(error) = terrain.write_gzip(&temporary) {
        let _ = fs::remove_file(&temporary);
        return Err(CtbError::TilesetIo(error.to_string()));
    }
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(CtbError::TilesetIo(error.to_string()));
    }
    Ok(())
}

fn set_child_if_present(
    mask: &mut ChildMask,
    children: &BTreeSet<TileCoord>,
    parent: TileCoord,
    offset_x: u32,
    offset_y: u32,
    flag: u8,
) {
    let Some(zoom) = parent.zoom.checked_add(1) else {
        return;
    };
    let Some(x) = parent
        .x
        .checked_mul(2)
        .and_then(|value| value.checked_add(offset_x))
    else {
        return;
    };
    let Some(y) = parent
        .y
        .checked_mul(2)
        .and_then(|value| value.checked_add(offset_y))
    else {
        return;
    };
    mask.set(flag, children.contains(&TileCoord { zoom, x, y }));
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use crate::{
        CtbError,
        grid::GlobalMercatorGrid,
        raster::{
            AffineTransform, Crs, RasterMetadata, RasterSampleType, RasterSource, RasterWindow,
            WindowRequest,
        },
    };

    use super::*;

    #[test]
    fn layer_json_covers_only_planned_tiles_for_both_profiles()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("ctb-rs-layer-json-{}", std::process::id()));
        fs::create_dir_all(&dir)?;
        let plan = TilesetPlan {
            max_zoom: 2,
            levels: vec![TilesetLevel {
                zoom: 2,
                tiles: vec![
                    TileCoord {
                        zoom: 2,
                        x: 1,
                        y: 1,
                    },
                    TileCoord {
                        zoom: 2,
                        x: 1,
                        y: 2,
                    },
                    TileCoord {
                        zoom: 2,
                        x: 2,
                        y: 1,
                    },
                    TileCoord {
                        zoom: 2,
                        x: 2,
                        y: 2,
                    },
                    TileCoord {
                        zoom: 2,
                        x: 3,
                        y: 3,
                    },
                ],
            }],
        };
        for (grid, projection) in [
            (
                Box::new(GlobalGeodeticGrid::new(65)?) as Box<dyn TileGrid>,
                "EPSG:4326",
            ),
            (
                Box::new(GlobalMercatorGrid::new(256)?) as Box<dyn TileGrid>,
                "EPSG:3857",
            ),
        ] {
            write_layer_json(&dir, grid.as_ref(), &plan)?;
            let layer: serde_json::Value =
                serde_json::from_slice(&fs::read(dir.join("layer.json"))?)?;
            assert_eq!(layer["projection"], projection);
            assert_eq!(layer["scheme"], "tms");
            assert_eq!(layer["format"], "heightmap-1.0");
            assert_eq!(layer["tiles"][0], "{z}/{x}/{y}.terrain");
            assert_eq!(layer["maxzoom"], 2);
            assert_eq!(
                layer["available"],
                serde_json::json!([[], [], [
                    {"startX": 1, "endX": 2, "startY": 1, "endY": 2},
                    {"startX": 3, "endX": 3, "startY": 3, "endY": 3}
                ]])
            );
        }
        assert!(
            write_layer_json(dir.join("missing"), &GlobalGeodeticGrid::new(65)?, &plan).is_err()
        );
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    fn metadata() -> Result<RasterMetadata, CtbError> {
        Ok(RasterMetadata {
            width: 20,
            height: 20,
            band_count: 1,
            crs: Crs::Epsg4326,
            transform: AffineTransform::north_up(-10.0, 10.0, 1.0, -1.0)?,
            no_data: None,
            sample_type: RasterSampleType::Float64,
        })
    }

    #[test]
    fn plans_direct_mercator_source_on_the_mercator_grid() -> Result<(), CtbError> {
        let metadata = RasterMetadata {
            width: 2,
            height: 2,
            band_count: 1,
            crs: Crs::Epsg3857,
            transform: AffineTransform::north_up(-100.0, 100.0, 100.0, -100.0)?,
            no_data: None,
            sample_type: RasterSampleType::Signed32,
        };
        let grid = GlobalMercatorGrid::new(256)?;
        let plan = TilesetPlan::from_raster_with_tile_grid(&metadata, &grid, Some(0), Some(0))?;
        assert_eq!(plan.max_zoom, 0);
        assert_eq!(
            plan.levels,
            vec![TilesetLevel {
                zoom: 0,
                tiles: vec![TileCoord {
                    zoom: 0,
                    x: 0,
                    y: 0,
                }],
            }]
        );
        Ok(())
    }

    #[test]
    fn plans_reprojected_source_on_the_mercator_grid() -> Result<(), CtbError> {
        let plan = TilesetPlan::from_raster_with_tile_grid(
            &metadata()?,
            &GlobalMercatorGrid::new(256)?,
            Some(0),
            Some(0),
        )?;
        assert_eq!(plan.max_zoom, 0);
        assert!(!plan.levels[0].tiles.is_empty());
        Ok(())
    }

    struct FlatRaster {
        metadata: RasterMetadata,
        value: f64,
    }

    impl FlatRaster {
        fn world() -> Result<Self, CtbError> {
            Ok(Self {
                metadata: RasterMetadata {
                    width: 65,
                    height: 65,
                    band_count: 1,
                    crs: Crs::Epsg4326,
                    transform: AffineTransform::north_up(-182.8125, 92.8125, 5.625, -2.8125)?,
                    no_data: None,
                    sample_type: RasterSampleType::Float64,
                },
                value: 100.0,
            })
        }
    }

    impl RasterSource for FlatRaster {
        fn metadata(&self) -> &RasterMetadata {
            &self.metadata
        }

        fn overview_count(&self) -> u16 {
            0
        }

        fn read_window(&self, request: WindowRequest) -> Result<RasterWindow, CtbError> {
            let width =
                usize::try_from(request.width).map_err(|_| CtbError::InvalidRasterWindow)?;
            let height =
                usize::try_from(request.height).map_err(|_| CtbError::InvalidRasterWindow)?;
            let count = width
                .checked_mul(height)
                .ok_or(CtbError::InvalidRasterWindow)?;
            Ok(RasterWindow {
                request,
                samples: vec![self.value; count].into(),
            })
        }
    }

    #[test]
    fn projected_rasters_use_the_same_coverage_and_child_masks_in_both_writers()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory =
            std::env::temp_dir().join(format!("ctb-rs-projected-{}", std::process::id()));
        let grid = GlobalGeodeticGrid::new(65)?;
        for (crs, x, y) in [
            (Crs::Epsg3857, 12_000_000.0, 2_700_000.0),
            (Crs::Epsg(4545), 498_000.0, 2_652_000.0),
        ] {
            let metadata = RasterMetadata {
                width: 16,
                height: 16,
                crs,
                transform: AffineTransform::north_up(x, y, 250.0, -250.0)?,
                ..metadata()?
            };
            let full = TilesetPlan::from_raster(&metadata, grid)?;
            assert_eq!(full.max_zoom, 11);
            assert_eq!(
                full,
                TilesetPlan::from_raster_with_tile_grid(&metadata, &grid, None, None)?
            );
            let source = || FlatRaster {
                metadata: metadata.clone(),
                value: 123.0,
            };
            let options = HeightmapTilesetOptions {
                start_zoom: Some(10),
                end_zoom: Some(10),
                ..HeightmapTilesetOptions::default()
            };
            let shared = directory.join("shared");
            let factory = directory.join("factory");
            let plan = write_heightmap_tileset_with_options(&source(), grid, &shared, options)?;
            let other = write_heightmap_tileset_with_factory(
                &|| Ok(Box::new(source())),
                &grid,
                &factory,
                options,
                None,
            )?;
            assert_eq!(plan, other);
            assert_eq!(plan.levels, [full.levels[10].clone()]);
            let mut has_elevation = false;
            let mut has_children = false;
            for &tile in &plan.levels[0].tiles {
                let terrain = HeightmapTerrain::read_gzip(terrain_path(&shared, tile))?;
                assert_eq!(
                    terrain,
                    HeightmapTerrain::read_gzip(terrain_path(&factory, tile))?
                );
                has_elevation |= terrain.heights.contains(&5615);
                has_children |= terrain.children != ChildMask::empty();
            }
            assert!(has_elevation && has_children, "{crs:?}");
        }
        fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn geodetic_grid_bounds_clamp_rounding_for_non_default_tile_size() -> Result<(), CtbError> {
        let grid = GlobalGeodeticGrid::new(67)?;
        let metadata = RasterMetadata {
            width: 16,
            height: 16,
            crs: Crs::Epsg4326,
            transform: AffineTransform::north_up(179.0, 1.0, 0.25, -0.25)?,
            ..metadata()?
        };
        let plan = TilesetPlan::from_raster(&metadata, grid)?;
        assert!(!plan.levels.is_empty());
        assert_eq!(
            plan,
            TilesetPlan::from_raster_with_tile_grid(&metadata, &grid, None, None)?
        );
        Ok(())
    }

    #[test]
    fn projected_resolution_uses_full_width_before_clipping_to_grid() -> Result<(), CtbError> {
        // A 10 km wide raster straddles the east edge of the geodetic grid.
        // 500 m per pixel gives zoom 10, even when only half is in bounds.
        let metadata = RasterMetadata {
            crs: Crs::Epsg3857,
            transform: AffineTransform::north_up(20_032_508.0, 10_000.0, 500.0, -500.0)?,
            ..metadata()?
        };
        let grid = GlobalGeodeticGrid::new(65)?;
        let plan = TilesetPlan::from_raster_with_tile_grid(&metadata, &grid, None, None)?;
        assert_eq!(plan.max_zoom, 10);
        assert_eq!(plan, TilesetPlan::from_raster(&metadata, grid)?);
        Ok(())
    }

    #[test]
    fn plans_all_intersecting_tiles_through_maximum_zoom() -> Result<(), CtbError> {
        let plan = TilesetPlan::from_raster(&metadata()?, GlobalGeodeticGrid::new(65)?)?;
        assert_eq!(plan.max_zoom, 2);
        assert_eq!(plan.levels.len(), 3);
        assert_eq!(plan.levels[0].tiles.len(), 2);
        assert!(plan.levels[2].tiles.contains(&TileCoord {
            zoom: 2,
            x: 3,
            y: 1
        }));
        Ok(())
    }

    #[test]
    fn maximum_zoom_has_no_representable_children() {
        let plan = TilesetPlan {
            max_zoom: 0,
            levels: vec![TilesetLevel {
                zoom: 0,
                tiles: vec![TileCoord {
                    zoom: 0,
                    x: 0,
                    y: 0,
                }],
            }],
        };
        let parent = TileCoord {
            zoom: u8::MAX,
            x: 0,
            y: 0,
        };
        assert_eq!(plan.child_mask_for(parent), ChildMask::empty());
    }

    #[test]
    fn derives_children_from_the_actual_next_level() -> Result<(), CtbError> {
        let plan = TilesetPlan {
            max_zoom: 1,
            levels: vec![
                TilesetLevel {
                    zoom: 0,
                    tiles: vec![TileCoord {
                        zoom: 0,
                        x: 0,
                        y: 0,
                    }],
                },
                TilesetLevel {
                    zoom: 1,
                    tiles: vec![
                        TileCoord {
                            zoom: 1,
                            x: 0,
                            y: 0,
                        },
                        TileCoord {
                            zoom: 1,
                            x: 1,
                            y: 1,
                        },
                    ],
                },
            ],
        };
        let mask = plan.child_mask_for(TileCoord {
            zoom: 0,
            x: 0,
            y: 0,
        });
        assert!(mask.contains(ChildMask::SOUTH_WEST));
        assert!(mask.contains(ChildMask::NORTH_EAST));
        assert!(!mask.contains(ChildMask::SOUTH_EAST));
        assert!(!mask.contains(ChildMask::NORTH_WEST));
        Ok(())
    }

    #[test]
    fn restricts_levels_to_the_requested_zoom_range() -> Result<(), CtbError> {
        let plan = TilesetPlan::from_raster_with_zoom_range(
            &metadata()?,
            GlobalGeodeticGrid::new(65)?,
            Some(2),
            Some(1),
        )?;
        assert_eq!(plan.max_zoom, 2);
        assert_eq!(
            plan.levels
                .iter()
                .map(|level| level.zoom)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        Ok(())
    }

    #[test]
    fn coverage_child_mask_is_independent_of_the_output_zoom_range() -> Result<(), CtbError> {
        let coverage = TilesetPlan::from_raster(&metadata()?, GlobalGeodeticGrid::new(65)?)?;
        let mask = coverage.child_mask_for(TileCoord {
            zoom: 1,
            x: 1,
            y: 0,
        });
        assert_ne!(mask, ChildMask::empty());
        Ok(())
    }

    #[test]
    fn rejects_zoom_ranges_outside_the_source_resolution() -> Result<(), CtbError> {
        let error = TilesetPlan::from_raster_with_zoom_range(
            &metadata()?,
            GlobalGeodeticGrid::new(65)?,
            Some(3),
            Some(0),
        )
        .expect_err("the source only supports zoom two");
        assert_eq!(
            error,
            CtbError::InvalidZoomRange {
                start: 3,
                end: 0,
                maximum: 2,
            }
        );
        Ok(())
    }

    #[test]
    fn shared_scan_rejects_small_grids_before_creating_output() -> Result<(), CtbError> {
        let directory =
            std::env::temp_dir().join(format!("ctb-rs-small-grid-{}", std::process::id()));
        let mut source = FlatRaster::world()?;
        source.metadata.width = 4096;
        source.metadata.height = 4096;
        source.metadata.transform =
            AffineTransform::north_up(-180.0, 90.0, 360.0 / 4096.0, -180.0 / 4096.0)?;
        let result = write_heightmap_tileset_with_options(
            &source,
            GlobalGeodeticGrid::new(64)?,
            &directory,
            HeightmapTilesetOptions {
                start_zoom: Some(0),
                ..HeightmapTilesetOptions::default()
            },
        );
        assert_eq!(result, Err(CtbError::InvalidTileSize(64)));
        assert!(!directory.exists());
        Ok(())
    }

    #[test]
    fn writes_ctb_paths_and_gzip_terrain_payloads() -> Result<(), Box<dyn std::error::Error>> {
        let directory = std::env::temp_dir().join(format!("ctb-rs-tileset-{}", std::process::id()));
        let source = FlatRaster::world()?;
        let plan =
            write_heightmap_tileset(&source, GlobalGeodeticGrid::new(65)?, &directory, false)?;
        assert_eq!(plan.max_zoom, 0);
        for tile in &plan.levels[0].tiles {
            let terrain = HeightmapTerrain::read_gzip(terrain_path(&directory, *tile))?;
            assert!(terrain.heights[0] == 5000 || terrain.heights[0] == 5500);
            assert_eq!(terrain.children, ChildMask::empty());
        }
        fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn resume_skips_existing_terrain_files() -> Result<(), Box<dyn std::error::Error>> {
        let directory =
            std::env::temp_dir().join(format!("ctb-rs-tileset-resume-{}", std::process::id()));
        let mut source = FlatRaster::world()?;
        write_heightmap_tileset(&source, GlobalGeodeticGrid::new(65)?, &directory, false)?;
        source.value = f64::NAN;
        write_heightmap_tileset(&source, GlobalGeodeticGrid::new(65)?, &directory, true)?;
        fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn factory_opens_one_source_for_metadata_and_each_worker()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory =
            std::env::temp_dir().join(format!("ctb-rs-tileset-factory-{}", std::process::id()));
        let opens = Arc::new(AtomicUsize::new(0));
        let factory_opens = Arc::clone(&opens);
        let factory = move || {
            factory_opens.fetch_add(1, Ordering::Relaxed);
            FlatRaster::world().map(|source| Box::new(source) as Box<dyn RasterSource>)
        };
        let grid = GlobalGeodeticGrid::new(65)?;
        write_heightmap_tileset_with_factory(
            &factory,
            &grid,
            &directory,
            HeightmapTilesetOptions {
                worker_count: 2,
                ..HeightmapTilesetOptions::default()
            },
            None,
        )?;
        assert_eq!(opens.load(Ordering::Relaxed), 3);
        fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn orders_pooled_tiles_top_to_bottom_row_major() {
        let mut tiles = vec![
            TileCoord {
                zoom: 1,
                x: 0,
                y: 0,
            },
            TileCoord {
                zoom: 1,
                x: 0,
                y: 1,
            },
            TileCoord {
                zoom: 1,
                x: 1,
                y: 0,
            },
            TileCoord {
                zoom: 1,
                x: 1,
                y: 1,
            },
            TileCoord {
                zoom: 2,
                x: 0,
                y: 0,
            },
            TileCoord {
                zoom: 2,
                x: 0,
                y: 1,
            },
            TileCoord {
                zoom: 2,
                x: 1,
                y: 0,
            },
            TileCoord {
                zoom: 2,
                x: 1,
                y: 1,
            },
        ];
        order_pooled_tiles_row_major(&mut tiles);
        assert_eq!(
            tiles,
            vec![
                TileCoord {
                    zoom: 2,
                    x: 0,
                    y: 1,
                },
                TileCoord {
                    zoom: 2,
                    x: 1,
                    y: 1,
                },
                TileCoord {
                    zoom: 2,
                    x: 0,
                    y: 0,
                },
                TileCoord {
                    zoom: 2,
                    x: 1,
                    y: 0,
                },
                TileCoord {
                    zoom: 1,
                    x: 0,
                    y: 1,
                },
                TileCoord {
                    zoom: 1,
                    x: 1,
                    y: 1,
                },
                TileCoord {
                    zoom: 1,
                    x: 0,
                    y: 0,
                },
                TileCoord {
                    zoom: 1,
                    x: 1,
                    y: 0,
                },
            ]
        );
    }

    #[test]
    fn executes_pooled_tiles_row_major_while_preserving_plan_order()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory =
            std::env::temp_dir().join(format!("ctb-rs-tileset-order-{}", std::process::id()));
        let source = FlatRaster {
            metadata: RasterMetadata {
                width: 256,
                height: 128,
                band_count: 1,
                crs: Crs::Epsg4326,
                transform: AffineTransform::north_up(-170.0, 80.0, 340.0 / 256.0, -160.0 / 128.0)?,
                no_data: None,
                sample_type: RasterSampleType::Float64,
            },
            value: 42.0,
        };
        let visited = Mutex::new(Vec::new());
        let plan = write_heightmap_tileset_with_progress(
            &source,
            GlobalGeodeticGrid::new(65)?,
            &directory,
            HeightmapTilesetOptions {
                start_zoom: Some(1),
                end_zoom: Some(1),
                worker_count: 1,
                ..HeightmapTilesetOptions::default()
            },
            Some(&|progress| {
                visited
                    .lock()
                    .expect("test visited mutex is not poisoned")
                    .push(progress.tile);
            }),
        )?;
        // Public TilesetPlan preserves column-major (x outer, y inner) ordering.
        assert_eq!(
            plan.levels[0].tiles,
            vec![
                TileCoord {
                    zoom: 1,
                    x: 0,
                    y: 0
                },
                TileCoord {
                    zoom: 1,
                    x: 0,
                    y: 1
                },
                TileCoord {
                    zoom: 1,
                    x: 1,
                    y: 0
                },
                TileCoord {
                    zoom: 1,
                    x: 1,
                    y: 1
                },
                TileCoord {
                    zoom: 1,
                    x: 2,
                    y: 0
                },
                TileCoord {
                    zoom: 1,
                    x: 2,
                    y: 1
                },
                TileCoord {
                    zoom: 1,
                    x: 3,
                    y: 0
                },
                TileCoord {
                    zoom: 1,
                    x: 3,
                    y: 1
                },
            ]
        );
        // Internal execution processes top-to-bottom row-major (y desc, x asc).
        let visited = visited
            .into_inner()
            .expect("test visited mutex is not poisoned");
        assert_eq!(
            visited,
            vec![
                TileCoord {
                    zoom: 1,
                    x: 0,
                    y: 1
                },
                TileCoord {
                    zoom: 1,
                    x: 1,
                    y: 1
                },
                TileCoord {
                    zoom: 1,
                    x: 2,
                    y: 1
                },
                TileCoord {
                    zoom: 1,
                    x: 3,
                    y: 1
                },
                TileCoord {
                    zoom: 1,
                    x: 0,
                    y: 0
                },
                TileCoord {
                    zoom: 1,
                    x: 1,
                    y: 0
                },
                TileCoord {
                    zoom: 1,
                    x: 2,
                    y: 0
                },
                TileCoord {
                    zoom: 1,
                    x: 3,
                    y: 0
                },
            ]
        );
        fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn row_major_execution_reuses_strip_cache_across_columns()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::collections::VecDeque;

        struct StripLruRaster {
            metadata: RasterMetadata,
            capacity_rows: usize,
            lru: Arc<Mutex<VecDeque<u32>>>,
            misses: Arc<AtomicUsize>,
        }

        impl RasterSource for StripLruRaster {
            fn metadata(&self) -> &RasterMetadata {
                &self.metadata
            }

            fn overview_count(&self) -> u16 {
                0
            }

            fn read_window(&self, request: WindowRequest) -> Result<RasterWindow, CtbError> {
                let mut lru = self.lru.lock().expect("test lru mutex is not poisoned");
                for row in request.y..request.y + request.height {
                    if let Some(pos) = lru.iter().position(|&cached| cached == row) {
                        lru.remove(pos);
                        lru.push_front(row);
                    } else {
                        self.misses.fetch_add(1, Ordering::Relaxed);
                        lru.push_front(row);
                        while lru.len() > self.capacity_rows {
                            lru.pop_back();
                        }
                    }
                }
                let count = usize::try_from(request.width)
                    .map_err(|_| CtbError::InvalidRasterWindow)?
                    .checked_mul(
                        usize::try_from(request.height)
                            .map_err(|_| CtbError::InvalidRasterWindow)?,
                    )
                    .ok_or(CtbError::InvalidRasterWindow)?;
                Ok(RasterWindow {
                    request,
                    samples: vec![10.0; count].into(),
                })
            }
        }

        let directory =
            std::env::temp_dir().join(format!("ctb-rs-tileset-strip-cache-{}", std::process::id()));
        let metadata = RasterMetadata {
            width: 320,
            height: 160,
            band_count: 1,
            crs: Crs::Epsg4326,
            transform: AffineTransform::north_up(-180.0, 90.0, 360.0 / 320.0, -180.0 / 160.0)?,
            no_data: None,
            sample_type: RasterSampleType::Float64,
        };
        let lru = Arc::new(Mutex::new(VecDeque::new()));
        let misses = Arc::new(AtomicUsize::new(0));
        // Cache holds 64 of the 160 rows (~1.5 zoom-2 tile rows, far less than a full column).
        let factory_meta = metadata.clone();
        let factory_lru = Arc::clone(&lru);
        let factory_misses = Arc::clone(&misses);
        let factory = move || {
            Ok(Box::new(StripLruRaster {
                metadata: factory_meta.clone(),
                capacity_rows: 64,
                lru: Arc::clone(&factory_lru),
                misses: Arc::clone(&factory_misses),
            }) as Box<dyn RasterSource>)
        };
        let grid = GlobalGeodeticGrid::new(65)?;
        write_heightmap_tileset_with_factory(
            &factory,
            &grid,
            &directory,
            HeightmapTilesetOptions {
                start_zoom: Some(2),
                end_zoom: Some(2),
                worker_count: 1,
                ..HeightmapTilesetOptions::default()
            },
            None,
        )?;
        fs::remove_dir_all(directory)?;
        // With 8 columns x 4 rows at zoom 2, column-major would miss ~160 * 8 = 1,280 rows;
        // row-major touches each of the 160 rows once (plus at most a few overlap rows).
        let total_misses = misses.load(Ordering::Relaxed);
        assert!(
            total_misses <= 200,
            "expected row-major execution to decode ~160 rows once, got {total_misses} misses"
        );
        Ok(())
    }
}

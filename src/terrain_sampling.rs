use crate::{
    CtbError,
    grid::{Bounds, GlobalGeodeticGrid, TileCoord, TileGrid},
    raster::{
        AffineTransform, RasterSource, RasterWindow, transform_bounds, transform_coordinate,
        transform_warp_coordinate,
    },
    sampling::{ResamplingMethod, sample_with_footprint_level},
    terrain::{HEIGHTMAP_SAMPLE_COUNT, HEIGHTMAP_TILE_SIZE},
};

// Per worker, for the raw sampling buffer only; decoder caches are additional.
// Eight bytes covers every RasterSamples representation, including F64 fallbacks.
const AVERAGE_READ_BUDGET_BYTES: usize = 64 * 1024 * 1024;
const AVERAGE_SAMPLE_BYTES: usize = std::mem::size_of::<f64>();

// Shared multi-zoom strip-scan budgets. The hard strip cap stays well below
// tiff-reader's 1 GiB default decode budget while allowing full aligned block
// rows (e.g. 81,000 × 512 Float32 ≈ 158 MiB) to decode in one parallel call.
const SHARED_SCAN_STRIP_TARGET_BYTES: usize = 64 * 1024 * 1024;
const SHARED_SCAN_STRIP_MAX_BYTES: usize = 256 * 1024 * 1024;
const SHARED_SCAN_MAX_STATE_BYTES: usize = 128 * 1024 * 1024;
const SHARED_SCAN_PARALLEL_PIXEL_THRESHOLD: usize = 256;

const SOURCE_WINDOW_STEP_COUNT: usize = 21;
const SOURCE_WINDOW_EPS: f64 = 1e-6;
const COORD_EPS: f64 = 1e-10;
const APPROX_TRANSFORM_MAX_ERROR: f64 = 0.125;

type PixelTransform<'a> = dyn Fn(f64, f64) -> Result<(f64, f64), CtbError> + 'a;

/// GDAL `VRTWarpedDataset` defaults to `min(nXSize,512)` by
/// `min(nYSize,128)` blocks (`vrtwarped.cpp`).
const VRT_BLOCK_MAX_WIDTH: u32 = 512;
const VRT_BLOCK_MAX_HEIGHT: u32 = 128;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TerrainSample {
    pub world_x: f64,
    pub world_y: f64,
    pub footprint: Bounds,
}

/// Plans the source-space pixels of one CTB terrain heightmap.
///
/// CTB creates the warp VRT with one pixel of west and north overlap.  Its
/// public GeoTransform is subsequently shifted back to the tile bounds, but
/// the warp transformer keeps the overlapped source-space pixels.  Therefore
/// a heightmap value represents the centre of that VRT pixel, not a node on
/// the nominal tile bounds.
///
/// The grid tile size and the heightmap tile size are independent: C++ uses
/// the profile default (65 for geodetic, 256 for mercator) for the grid, but
/// always reads `TILE_SIZE` (65) heights from the VRT (`config.hpp`).  For
/// mercator terrain the VRT is 256x256 but only the upper-left 65x65 pixels
/// are read. GDAL warps that VRT as 256x128 blocks, so the pooled source
/// window and margins must use the block size rather than the heightmap size.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TerrainSamplePlan {
    bounds: Bounds,
    grid_tile_size: u32,
    warp_block_width: u32,
    warp_block_height: u32,
    heightmap_size: u32,
    cell_width: f64,
    cell_height: f64,
    target_crs: crate::raster::Crs,
}

impl TerrainSamplePlan {
    pub(crate) fn validate_grid_size(size: u32) -> Result<(), CtbError> {
        if size < HEIGHTMAP_TILE_SIZE as u32 {
            return Err(CtbError::InvalidTileSize(size));
        }
        Ok(())
    }

    pub fn new(grid: GlobalGeodeticGrid, coord: TileCoord) -> Result<Self, CtbError> {
        Self::from_grid(&grid, coord)
    }

    pub fn from_grid(grid: &dyn TileGrid, coord: TileCoord) -> Result<Self, CtbError> {
        let grid_tile_size = grid.tile_size();
        Self::validate_grid_size(grid_tile_size)?;
        let bounds = grid.tile_bounds(coord)?;
        let warp_block_width = grid_tile_size.min(VRT_BLOCK_MAX_WIDTH);
        let warp_block_height = grid_tile_size.min(VRT_BLOCK_MAX_HEIGHT);
        let cells_per_edge = f64::from(grid_tile_size - 1);
        Ok(Self {
            bounds,
            grid_tile_size,
            warp_block_width,
            warp_block_height,
            heightmap_size: HEIGHTMAP_TILE_SIZE as u32,
            cell_width: bounds.width() / cells_per_edge,
            cell_height: bounds.height() / cells_per_edge,
            target_crs: grid.crs(),
        })
    }

    pub fn heightmap_size(self) -> u32 {
        self.heightmap_size
    }

    pub fn sample(self, row: u32, column: u32) -> Option<TerrainSample> {
        if row >= self.heightmap_size || column >= self.heightmap_size {
            return None;
        }
        let world_x = self.bounds.min_x + self.cell_width * (f64::from(column) - 0.5);
        let world_y = self.bounds.max_y - self.cell_height * (f64::from(row) - 0.5);
        let half_width = self.cell_width / 2.0;
        let half_height = self.cell_height / 2.0;
        Some(TerrainSample {
            world_x,
            world_y,
            footprint: Bounds::new(
                world_x - half_width,
                world_y - half_height,
                world_x + half_width,
                world_y + half_height,
            )
            .ok()?,
        })
    }

    pub fn sample_heights(
        self,
        source: &dyn RasterSource,
        method: ResamplingMethod,
    ) -> Result<Vec<f64>, CtbError> {
        // This mirrors the `GDALSuggestedWarpOutput2` ratio used by CTB's
        // overview chooser after reprojection to the source CRS.
        let target_ratio = 1.0 / source.metadata().transform.pixel_width;
        let level = source.sampling_level_for_ratio(target_ratio)?;
        if method == ResamplingMethod::Average {
            return self.sample_average_with_gdal_window(source, &level);
        }
        let mut heights = Vec::new();
        for row in 0..self.heightmap_size {
            for column in 0..self.heightmap_size {
                let sample = self
                    .sample(row, column)
                    .ok_or(CtbError::InvalidRasterWindow)?;
                let (world_x, world_y) = transform_coordinate(
                    sample.world_x,
                    sample.world_y,
                    &self.target_crs,
                    &source.metadata().crs,
                )?;
                let footprint =
                    transform_bounds(sample.footprint, &self.target_crs, &source.metadata().crs)?;
                heights.push(sample_with_footprint_level(
                    source, &level, world_x, world_y, footprint, method,
                )?);
            }
        }
        Ok(heights)
    }

    /// C++ TerrainTiler keeps the overlap destination transform even though it
    /// later overwrites the VRT's public GeoTransform. The warp kernel then
    /// computes one pooled base-dataset window from that overlap transform and
    /// averages each destination pixel against the pooled source window.
    fn sample_average_with_gdal_window(
        self,
        source: &dyn RasterSource,
        level: &crate::raster::SamplingLevel,
    ) -> Result<Vec<f64>, CtbError> {
        self.sample_average_with_budget(source, level, AVERAGE_READ_BUDGET_BYTES)
    }

    fn sample_average_with_budget(
        self,
        source: &dyn RasterSource,
        level: &crate::raster::SamplingLevel,
        budget_bytes: usize,
    ) -> Result<Vec<f64>, CtbError> {
        let max_samples = budget_bytes / AVERAGE_SAMPLE_BYTES;
        if max_samples == 0 {
            return Err(CtbError::InvalidRasterWindow);
        }
        let overlap =
            overlap_destination_transform(self.bounds, self.cell_width, self.cell_height)?;
        let source_transform = &level.metadata.transform;
        let transform = |dst_x: f64, dst_y: f64| {
            if self.target_crs == source.metadata().crs {
                Ok(dst_to_src(dst_x, dst_y, &overlap, source_transform))
            } else {
                let world_x = dst_x.mul_add(overlap.pixel_width, overlap.origin_x);
                let world_y = dst_y.mul_add(overlap.pixel_height, overlap.origin_y);
                let (source_x, source_y) = transform_warp_coordinate(
                    world_x,
                    world_y,
                    &self.target_crs,
                    &source.metadata().crs,
                )?;
                Ok((
                    source_transform.world_to_pixel_x(source_x),
                    source_transform.world_to_pixel_y(source_y),
                ))
            }
        };
        let (src_x_off, src_y_off, src_x_size, src_y_size) = compute_source_window_with_transform(
            level.data_width,
            level.data_height,
            self.warp_block_width,
            self.warp_block_height,
            &transform,
        )?;
        let margin_x = average_margin(self.warp_block_width as i32, src_x_size);
        let margin_y = average_margin(self.warp_block_height as i32, src_y_size);
        if src_x_size == 0 || src_y_size == 0 {
            // GDAL WarpRegion skips the warp entirely for an empty source
            // window and leaves the destination buffer initialized to zero.
            return Ok(vec![0.0; HEIGHTMAP_SAMPLE_COUNT]);
        }
        let width = usize::try_from(src_x_size).map_err(|_| CtbError::InvalidRasterWindow)?;
        let height = usize::try_from(src_y_size).map_err(|_| CtbError::InvalidRasterWindow)?;
        let count = width
            .checked_mul(height)
            .ok_or(CtbError::InvalidRasterWindow)?;
        let request = crate::raster::WindowRequest {
            x: u32::try_from(src_x_off).map_err(|_| CtbError::InvalidRasterWindow)?,
            y: u32::try_from(src_y_off).map_err(|_| CtbError::InvalidRasterWindow)?,
            width: u32::try_from(src_x_size).map_err(|_| CtbError::InvalidRasterWindow)?,
            height: u32::try_from(src_y_size).map_err(|_| CtbError::InvalidRasterWindow)?,
            overview: level.level,
        };
        let window = if count <= max_samples {
            Some(source.read_sampling_window(level, request)?)
        } else {
            None
        };
        let average_window = match &window {
            Some(window) => AverageWindow::new(window)?,
            None => AverageWindow {
                offset_x: f64::from(request.x),
                offset_y: f64::from(request.y),
                width_f64: f64::from(request.width),
                height_f64: f64::from(request.height),
                no_data: None,
                data: AverageData::Bounded {
                    source,
                    level,
                    request,
                    max_samples,
                },
            },
        }
        .with_no_data(level.metadata.no_data);
        let mut heights = Vec::with_capacity(HEIGHTMAP_SAMPLE_COUNT);
        let mut x1 = vec![0.0; self.warp_block_width as usize];
        let mut y1 = vec![0.0; self.warp_block_width as usize];
        let mut x2 = vec![0.0; self.warp_block_width as usize];
        let mut y2 = vec![0.0; self.warp_block_width as usize];
        for row in 0..self.heightmap_size {
            compute_average_line_coords_with_transform(
                &mut x1,
                &mut y1,
                &mut x2,
                &mut y2,
                f64::from(row),
                &transform,
            )?;
            for column in 0..self.heightmap_size {
                let value = sample_average_pixel(
                    &average_window,
                    x1[column as usize],
                    y1[column as usize],
                    x2[column as usize],
                    y2[column as usize],
                    margin_x,
                    margin_y,
                )?;
                heights.push(round_to_working_type(value, level.metadata.sample_type));
            }
        }
        Ok(heights)
    }
}

/// GWKAverageOrModeComputeLineCoords with the CTB approx transformer
/// (gdalwarpkernel.cpp:6873). The transform is run for the full VRT block
/// scanline, even though only the upper-left heightmap-sized columns are
/// consumed.
#[cfg(test)]
fn compute_average_line_coords(
    x1: &mut [f64],
    y1: &mut [f64],
    x2: &mut [f64],
    y2: &mut [f64],
    dst_y: f64,
    dst_gt: &AffineTransform,
    src_gt: &AffineTransform,
) {
    let result =
        compute_average_line_coords_with_transform(x1, y1, x2, y2, dst_y, &|dst_x, dst_y| {
            Ok(dst_to_src(dst_x, dst_y, dst_gt, src_gt))
        });
    result.expect("affine terrain transform cannot fail");
}

fn compute_average_line_coords_with_transform(
    x1: &mut [f64],
    y1: &mut [f64],
    x2: &mut [f64],
    y2: &mut [f64],
    dst_y: f64,
    transform: &PixelTransform<'_>,
) -> Result<(), CtbError> {
    debug_assert_eq!(x1.len(), y1.len());
    debug_assert_eq!(x2.len(), y2.len());
    debug_assert_eq!(x1.len(), x2.len());
    for (index, x) in x1.iter_mut().enumerate() {
        *x = index as f64;
    }
    for y in y1.iter_mut() {
        *y = dst_y;
    }
    for (index, x) in x2.iter_mut().enumerate() {
        *x = (index + 1) as f64;
    }
    for y in y2.iter_mut() {
        *y = dst_y + 1.0;
    }
    let success = gdal_approx_transform_row_with_transform(x1, y1, transform)?;
    debug_assert!(success);
    let success = gdal_approx_transform_row_with_transform(x2, y2, transform)?;
    debug_assert!(success);
    Ok(())
}

fn overlap_destination_transform(
    bounds: Bounds,
    cell_width: f64,
    cell_height: f64,
) -> Result<AffineTransform, CtbError> {
    AffineTransform::north_up(
        bounds.min_x - cell_width,
        bounds.max_y + cell_height,
        cell_width,
        -cell_height,
    )
}

fn dst_to_src(
    dst_x: f64,
    dst_y: f64,
    dst_gt: &AffineTransform,
    src_gt: &AffineTransform,
) -> (f64, f64) {
    // GDALGenImgProjTransformer's forward pass is written as
    // `origin + pixel * pixel_size` (gdaltransformer.cpp:3124-3140). The C++
    // build contracts that expression to FMA on this platform, so use mul_add
    // to reproduce the exact oracle bits.
    let world_x = dst_x.mul_add(dst_gt.pixel_width, dst_gt.origin_x);
    let world_y = dst_y.mul_add(dst_gt.pixel_height, dst_gt.origin_y);
    (
        src_gt.world_to_pixel_x(world_x),
        src_gt.world_to_pixel_y(world_y),
    )
}

/// GDALGenImgProjTransform applied to a whole destination scanline.
fn gdal_gen_img_proj_transform_row_with_transform(
    dst_x: &mut [f64],
    dst_y: &mut [f64],
    transform: &PixelTransform<'_>,
) -> Result<bool, CtbError> {
    for index in 0..dst_x.len() {
        let (src_x, src_y) = transform(dst_x[index], dst_y[index])?;
        dst_x[index] = src_x;
        dst_y[index] = src_y;
    }
    Ok(true)
}

/// GDALApproxTransform for the constant-y scanline used by
/// GWKAverageOrModeComputeLineCoords.
fn gdal_approx_transform_row_with_transform(
    dst_x: &mut [f64],
    dst_y: &mut [f64],
    transform: &PixelTransform<'_>,
) -> Result<bool, CtbError> {
    let n_points = dst_x.len();
    if n_points == 0 {
        return Ok(true);
    }
    let n_middle = (n_points - 1) / 2;
    if dst_y[0] != dst_y[n_points - 1]
        || dst_y[0] != dst_y[n_middle]
        || dst_x[0] == dst_x[n_points - 1]
        || dst_x[0] == dst_x[n_middle]
        || n_points <= 5
    {
        return gdal_gen_img_proj_transform_row_with_transform(dst_x, dst_y, transform);
    }

    let mut sme_x = [dst_x[0], dst_x[n_middle], dst_x[n_points - 1]];
    let mut sme_y = [dst_y[0], dst_y[n_middle], dst_y[n_points - 1]];
    if !gdal_gen_img_proj_transform_row_with_transform(&mut sme_x, &mut sme_y, transform)? {
        return gdal_gen_img_proj_transform_row_with_transform(dst_x, dst_y, transform);
    }

    gdal_approx_transform_internal_with_transform(dst_x, dst_y, &sme_x, &sme_y, transform)
}

fn gdal_approx_transform_internal_with_transform(
    dst_x: &mut [f64],
    dst_y: &mut [f64],
    sme_x: &[f64; 3],
    sme_y: &[f64; 3],
    transform: &PixelTransform<'_>,
) -> Result<bool, CtbError> {
    // Invalid anchors cannot interpolate neighboring pixels. Transform the
    // original scanline points individually so valid samples are preserved.
    if sme_x.iter().chain(sme_y).any(|value| !value.is_finite()) {
        return gdal_gen_img_proj_transform_row_with_transform(dst_x, dst_y, transform);
    }

    let n_points = dst_x.len();
    let n_middle = (n_points - 1) / 2;
    let df_delta_x = (sme_x[2] - sme_x[0]) / (dst_x[n_points - 1] - dst_x[0]);
    let df_delta_y = (sme_y[2] - sme_y[0]) / (dst_x[n_points - 1] - dst_x[0]);
    // The C++ build contracts the interpolation expressions to FMA; without
    // mul_add the recursive approximation drifts 1e-14 and changes rounded
    // Mercator terrain values on source-pixel boundaries.
    let df_error = ((dst_x[n_middle] - dst_x[0]).mul_add(df_delta_x, sme_x[0]) - sme_x[1]).abs()
        + ((dst_x[n_middle] - dst_x[0]).mul_add(df_delta_y, sme_y[0]) - sme_y[1]).abs();

    if df_error <= APPROX_TRANSFORM_MAX_ERROR {
        for index in (0..n_points).rev() {
            let df_dist = dst_x[index] - dst_x[0];
            dst_x[index] = df_dist.mul_add(df_delta_x, sme_x[0]);
            dst_y[index] = df_dist.mul_add(df_delta_y, sme_y[0]);
        }
        return Ok(true);
    }

    let x_middle = [
        dst_x[(n_middle - 1) / 2],
        dst_x[n_middle - 1],
        dst_x[n_middle + (n_points - n_middle - 1) / 2],
    ];
    let y_middle = [
        dst_y[(n_middle - 1) / 2],
        dst_y[n_middle - 1],
        dst_y[n_middle + (n_points - n_middle - 1) / 2],
    ];

    let use_base_transform_half1 = n_middle <= 5
        || dst_y[0] != dst_y[n_middle - 1]
        || dst_y[0] != dst_y[(n_middle - 1) / 2]
        || dst_x[0] == dst_x[n_middle - 1]
        || dst_x[0] == dst_x[(n_middle - 1) / 2];
    let use_base_transform_half2 = n_points - n_middle <= 5
        || dst_y[n_middle] != dst_y[n_points - 1]
        || dst_y[n_middle] != dst_y[n_middle + (n_points - n_middle - 1) / 2]
        || dst_x[n_middle] == dst_x[n_points - 1]
        || dst_x[n_middle] == dst_x[n_middle + (n_points - n_middle - 1) / 2];

    let mut transformed_middle_x = x_middle;
    let mut transformed_middle_y = y_middle;
    let mut success = true;
    if !use_base_transform_half1 && !use_base_transform_half2 {
        success = gdal_gen_img_proj_transform_row_with_transform(
            &mut transformed_middle_x,
            &mut transformed_middle_y,
            transform,
        )?;
    } else if !use_base_transform_half1 {
        success = gdal_gen_img_proj_transform_row_with_transform(
            &mut transformed_middle_x[..2],
            &mut transformed_middle_y[..2],
            transform,
        )?;
    } else if !use_base_transform_half2 {
        success = gdal_gen_img_proj_transform_row_with_transform(
            &mut transformed_middle_x[2..],
            &mut transformed_middle_y[2..],
            transform,
        )?;
    }

    if !success {
        return fallback_approx_transform_halves_with_transform(
            dst_x, dst_y, n_middle, sme_x, sme_y, transform,
        );
    }

    if !use_base_transform_half1 {
        let half_sme_x = [sme_x[0], transformed_middle_x[0], transformed_middle_x[1]];
        let half_sme_y = [sme_y[0], transformed_middle_y[0], transformed_middle_y[1]];
        if !gdal_approx_transform_internal_with_transform(
            &mut dst_x[..n_middle],
            &mut dst_y[..n_middle],
            &half_sme_x,
            &half_sme_y,
            transform,
        )? {
            return Ok(false);
        }
    } else if !gdal_gen_img_proj_transform_row_with_transform(
        &mut dst_x[1..n_middle],
        &mut dst_y[1..n_middle],
        transform,
    )? {
        return Ok(false);
    } else {
        dst_x[0] = sme_x[0];
        dst_y[0] = sme_y[0];
    }

    if !use_base_transform_half2 {
        let half_sme_x = [sme_x[1], transformed_middle_x[2], sme_x[2]];
        let half_sme_y = [sme_y[1], transformed_middle_y[2], sme_y[2]];
        if !gdal_approx_transform_internal_with_transform(
            &mut dst_x[n_middle..],
            &mut dst_y[n_middle..],
            &half_sme_x,
            &half_sme_y,
            transform,
        )? {
            return Ok(false);
        }
    } else if !gdal_gen_img_proj_transform_row_with_transform(
        &mut dst_x[n_middle + 1..n_points - 1],
        &mut dst_y[n_middle + 1..n_points - 1],
        transform,
    )? {
        return Ok(false);
    } else {
        dst_x[n_middle] = sme_x[1];
        dst_y[n_middle] = sme_y[1];
        dst_x[n_points - 1] = sme_x[2];
        dst_y[n_points - 1] = sme_y[2];
    }

    Ok(true)
}

fn fallback_approx_transform_halves_with_transform(
    dst_x: &mut [f64],
    dst_y: &mut [f64],
    n_middle: usize,
    sme_x: &[f64; 3],
    sme_y: &[f64; 3],
    transform: &PixelTransform<'_>,
) -> Result<bool, CtbError> {
    let n_points = dst_x.len();
    let mut success = gdal_gen_img_proj_transform_row_with_transform(
        &mut dst_x[1..n_middle],
        &mut dst_y[1..n_middle],
        transform,
    )?;
    success &= gdal_gen_img_proj_transform_row_with_transform(
        &mut dst_x[n_middle + 1..n_points - 1],
        &mut dst_y[n_middle + 1..n_points - 1],
        transform,
    )?;
    dst_x[0] = sme_x[0];
    dst_y[0] = sme_y[0];
    dst_x[n_middle] = sme_x[1];
    dst_y[n_middle] = sme_y[1];
    dst_x[n_points - 1] = sme_x[2];
    dst_y[n_points - 1] = sme_y[2];
    Ok(success)
}

fn round_if_close(value: f64) -> f64 {
    let rounded = value.round();
    if (rounded - value).abs() < SOURCE_WINDOW_EPS {
        rounded
    } else {
        value
    }
}

/// GDALWarpOperation::ComputeSourceWindow for GRA_Average
/// (gdalwarpoperation.cpp:3037). The transformer uses the overview
/// GeoTransform, but psWarpOptions->hSrcDS remains the base dataset, so the
/// final clamp and window size use level.data_width/data_height. The
/// destination edge is sampled with independent X/Y block dimensions.
#[cfg(test)]
fn compute_source_window(
    dst_gt: &AffineTransform,
    src_gt: &AffineTransform,
    base_width: u32,
    base_height: u32,
    destination_width: u32,
    destination_height: u32,
) -> (i32, i32, i32, i32) {
    compute_source_window_with_transform(
        base_width,
        base_height,
        destination_width,
        destination_height,
        &|dst_x, dst_y| Ok(dst_to_src(dst_x, dst_y, dst_gt, src_gt)),
    )
    .expect("affine terrain transform cannot fail")
}

fn compute_source_window_with_transform(
    base_width: u32,
    base_height: u32,
    destination_width: u32,
    destination_height: u32,
    transform: &PixelTransform<'_>,
) -> Result<(i32, i32, i32, i32), CtbError> {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;

    let mut include_point = |dst_x, dst_y| -> Result<bool, CtbError> {
        let (src_x, src_y) = transform(dst_x, dst_y)?;
        if !src_x.is_finite() || !src_y.is_finite() {
            return Ok(false);
        }
        min_x = min_x.min(src_x);
        min_y = min_y.min(src_y);
        max_x = max_x.max(src_x);
        max_y = max_y.max(src_y);
        Ok(true)
    };
    let mut valid_edge = true;
    let segments = SOURCE_WINDOW_STEP_COUNT - 1;
    let step_x = |step: usize| (step as f64 / segments as f64) * f64::from(destination_width);
    let step_y = |step: usize| (step as f64 / segments as f64) * f64::from(destination_height);
    for step in 0..SOURCE_WINDOW_STEP_COUNT {
        for (dst_x, dst_y) in [
            (step_x(step), 0.0),
            (step_x(step), f64::from(destination_height)),
            (0.0, step_y(step)),
            (f64::from(destination_width), step_y(step)),
        ] {
            valid_edge &= include_point(dst_x, dst_y)?;
        }
    }
    if !valid_edge {
        // A projection domain can intersect the tile interior even when its
        // edge provides too few valid points to bound the source window.
        for row in 1..segments {
            for column in 1..segments {
                include_point(step_x(column), step_y(row))?;
            }
        }
    }

    if !min_x.is_finite() || !min_y.is_finite() || !max_x.is_finite() || !max_y.is_finite() {
        return Ok((0, 0, 0, 0));
    }

    let min_x = round_if_close(min_x);
    let min_y = round_if_close(min_y);
    let max_x = round_if_close(max_x);
    let max_y = round_if_close(max_y);

    let base_width_f = f64::from(base_width);
    let base_height_f = f64::from(base_height);
    let min_x_clamped = min_x.max(0.0) as i32;
    let min_y_clamped = min_y.max(0.0) as i32;
    let max_x_clamped = max_x.ceil().clamp(0.0, base_width_f) as i32;
    let max_y_clamped = max_y.ceil().clamp(0.0, base_height_f) as i32;

    let src_x_off = min_x_clamped.max(0).min(base_width as i32);
    let src_x_size = (max_x_clamped - src_x_off)
        .max(0)
        .min(base_width as i32 - src_x_off);
    let src_y_off = min_y_clamped.max(0).min(base_height as i32);
    let src_y_size = (max_y_clamped - src_y_off)
        .max(0)
        .min(base_height as i32 - src_y_off);

    Ok((src_x_off, src_y_off, src_x_size, src_y_size))
}

/// GDALWarpKernel::PerformWarp margin verified against the real COG oracle.
///
/// GDAL computes `df_scale` from the current pooled source window size, not
/// from the source/destination pixel-size ratio. X and Y margins use their
/// own window dimensions.
fn average_margin(destination_size: i32, source_size: i32) -> i32 {
    let df_scale = warp_scale(destination_size, source_size);
    2i32.saturating_mul(1i32.max((1.0 / df_scale).ceil() as i32))
}

fn warp_scale(destination_size: i32, source_size: i32) -> f64 {
    let destination = f64::from(destination_size);
    let source = f64::from(source_size);
    let source_extra = 0.0;
    let mut df_scale = destination / source;
    if source >= destination && source <= destination + source_extra {
        df_scale = 1.0;
    }
    if df_scale < 1.0 {
        let df_reciprocal = 1.0 / df_scale;
        let n_reciprocal = (df_reciprocal + 0.5) as i32;
        if (df_reciprocal - f64::from(n_reciprocal)).abs() < 0.05 {
            df_scale = 1.0 / f64::from(n_reciprocal);
        }
    }
    df_scale
}

/// A pooled source window whose layout has been validated once for repeated
/// heightmap-pixel averaging.
struct AverageWindow<'a> {
    offset_x: f64,
    offset_y: f64,
    width_f64: f64,
    height_f64: f64,
    no_data: Option<f64>,
    data: AverageData<'a>,
}

enum AverageData<'a> {
    Pooled(&'a RasterWindow),
    Bounded {
        source: &'a dyn RasterSource,
        level: &'a crate::raster::SamplingLevel,
        request: crate::raster::WindowRequest,
        max_samples: usize,
    },
}

impl<'a> AverageWindow<'a> {
    fn new(window: &'a RasterWindow) -> Result<Self, CtbError> {
        let width =
            usize::try_from(window.request.width).map_err(|_| CtbError::InvalidRasterWindow)?;
        let height =
            usize::try_from(window.request.height).map_err(|_| CtbError::InvalidRasterWindow)?;
        let count = width
            .checked_mul(height)
            .ok_or(CtbError::InvalidRasterWindow)?;
        if window.samples.len() != count {
            return Err(CtbError::RasterRead(format!(
                "source window returned {} samples, expected {count}",
                window.samples.len()
            )));
        }
        Ok(Self {
            offset_x: f64::from(window.request.x),
            offset_y: f64::from(window.request.y),
            width_f64: f64::from(window.request.width),
            height_f64: f64::from(window.request.height),
            no_data: None,
            data: AverageData::Pooled(window),
        })
    }

    fn with_no_data(mut self, no_data: Option<f64>) -> Self {
        self.no_data = no_data;
        self
    }
}

/// GWKAverageOrModeComputeSourceCoords plus the GRA_Average weighted
/// incremental average loop (gdalwarpkernel.cpp:6919, 7140).
fn sample_average_pixel(
    window: &AverageWindow<'_>,
    x1: f64,
    y1: f64,
    x2: f64,
    y2: f64,
    margin_x: i32,
    margin_y: i32,
) -> Result<f64, CtbError> {
    let margin_x_f = f64::from(margin_x);
    let margin_y_f = f64::from(margin_y);
    let offset_x = window.offset_x;
    let offset_y = window.offset_y;
    let window_width_f = window.width_f64;
    let window_height_f = window.height_f64;

    if !(x1 - offset_x >= -margin_x_f
        && x2 - offset_x >= -margin_x_f
        && y1 - offset_y >= -margin_y_f
        && y2 - offset_y >= -margin_y_f
        && x1 - offset_x - window_width_f <= margin_x_f
        && x2 - offset_x - window_width_f <= margin_x_f
        && y1 - offset_y - window_height_f <= margin_y_f
        && y2 - offset_y - window_height_f <= margin_y_f)
    {
        return Ok(0.0);
    }

    let df_x_min = x1.min(x2) - offset_x;
    let df_x_max = x1.max(x2) - offset_x;
    let df_y_min = y1.min(y2) - offset_y;
    let df_y_max = y1.max(y2) - offset_y;

    if !(df_x_max > -COORD_EPS && df_x_min < window_width_f + COORD_EPS) {
        return Ok(0.0);
    }
    if !(df_y_max > -COORD_EPS && df_y_min < window_height_f + COORD_EPS) {
        return Ok(0.0);
    }

    let i_src_x_min = ((df_x_min + COORD_EPS).max(0.0)).floor() as i32;
    let mut i_src_x_max = ((df_x_max - COORD_EPS).ceil().min(window_width_f)) as i32;
    if i_src_x_min == i_src_x_max && f64::from(i_src_x_max) < window_width_f {
        i_src_x_max += 1;
    }
    let i_src_y_min = ((df_y_min + COORD_EPS).max(0.0)).floor() as i32;
    let mut i_src_y_max = ((df_y_max - COORD_EPS).ceil().min(window_height_f)) as i32;
    if i_src_y_min == i_src_y_max && f64::from(i_src_y_max) < window_height_f {
        i_src_y_max += 1;
    }

    let src_x_min = usize::try_from(i_src_x_min).map_err(|_| CtbError::InvalidRasterWindow)?;
    let src_y_min = usize::try_from(i_src_y_min).map_err(|_| CtbError::InvalidRasterWindow)?;
    let src_x_count =
        usize::try_from(i_src_x_max - i_src_x_min).map_err(|_| CtbError::InvalidRasterWindow)?;
    let src_y_count =
        usize::try_from(i_src_y_max - i_src_y_min).map_err(|_| CtbError::InvalidRasterWindow)?;
    let first_weight_y =
        compute_weight_y(i_src_y_min, i_src_y_min, i_src_y_max, df_y_min, df_y_max);
    let last_weight_y = if src_y_count > 1 {
        compute_weight_y(
            i_src_y_max - 1,
            i_src_y_min,
            i_src_y_max,
            df_y_min,
            df_y_max,
        )
    } else {
        0.0
    };

    let mut value = 0.0;
    let mut total_weight = 0.0;
    if src_x_count == 0 || src_y_count == 0 {
        return Ok(0.0);
    }
    let max_samples = match &window.data {
        AverageData::Pooled(_) => usize::MAX,
        AverageData::Bounded { max_samples, .. } => *max_samples,
    };
    let batch_width = src_x_count.min(max_samples);
    let batch_height = (max_samples / batch_width).min(src_y_count);
    // Horizontal splitting is only used when a full row exceeds the budget.
    // In that case batch_height is one, preserving the original row-major order.
    for batch_y in (0..src_y_count).step_by(batch_height) {
        let rows = batch_height.min(src_y_count - batch_y);
        for batch_x in (0..src_x_count).step_by(batch_width) {
            let columns = batch_width.min(src_x_count - batch_x);
            let owned;
            let (samples, stride, read_x, read_y) = match &window.data {
                AverageData::Pooled(pooled) => {
                    (&pooled.samples, pooled.request.width as usize, 0, 0)
                }
                AverageData::Bounded {
                    source,
                    level,
                    request,
                    ..
                } => {
                    let read_x = src_x_min + batch_x;
                    let read_y = src_y_min + batch_y;
                    owned = source.read_sampling_window(
                        level,
                        crate::raster::WindowRequest {
                            x: request
                                .x
                                .checked_add(
                                    u32::try_from(read_x)
                                        .map_err(|_| CtbError::InvalidRasterWindow)?,
                                )
                                .ok_or(CtbError::InvalidRasterWindow)?,
                            y: request
                                .y
                                .checked_add(
                                    u32::try_from(read_y)
                                        .map_err(|_| CtbError::InvalidRasterWindow)?,
                                )
                                .ok_or(CtbError::InvalidRasterWindow)?,
                            width: u32::try_from(columns)
                                .map_err(|_| CtbError::InvalidRasterWindow)?,
                            height: u32::try_from(rows)
                                .map_err(|_| CtbError::InvalidRasterWindow)?,
                            overview: request.overview,
                        },
                    )?;
                    AverageWindow::new(&owned)?;
                    (&owned.samples, columns, read_x, read_y)
                }
            };
            for local_y in batch_y..batch_y + rows {
                let df_weight_y = if local_y == 0 {
                    first_weight_y
                } else if local_y + 1 == src_y_count {
                    last_weight_y
                } else {
                    1.0
                };
                let first_weight_x = compute_weight(
                    i_src_x_min,
                    df_weight_y,
                    i_src_x_min,
                    i_src_x_max,
                    df_x_min,
                    df_x_max,
                );
                let last_weight_x = if src_x_count > 1 {
                    compute_weight(
                        i_src_x_max - 1,
                        df_weight_y,
                        i_src_x_min,
                        i_src_x_max,
                        df_x_min,
                        df_x_max,
                    )
                } else {
                    0.0
                };
                let row_offset = (src_y_min + local_y - read_y)
                    .checked_mul(stride)
                    .and_then(|offset| offset.checked_add(src_x_min + batch_x - read_x))
                    .ok_or(CtbError::InvalidRasterWindow)?;
                for local_x in batch_x..batch_x + columns {
                    let df_weight = if local_x == 0 {
                        first_weight_x
                    } else if local_x + 1 == src_x_count {
                        last_weight_x
                    } else {
                        df_weight_y
                    };
                    if df_weight <= 0.0 {
                        continue;
                    }
                    let sample = samples
                        .get(row_offset + local_x - batch_x)
                        .ok_or(CtbError::InvalidRasterWindow)?;
                    if !sample.is_finite() {
                        continue;
                    }
                    if window.no_data.is_some_and(|no_data| no_data == sample) {
                        continue;
                    }
                    total_weight += df_weight;
                    let ratio = df_weight / total_weight;
                    value = ratio.mul_add(sample - value, value);
                }
            }
        }
    }
    if total_weight == 0.0 {
        return Ok(0.0);
    }
    Ok(value)
}

fn compute_weight_y(
    i_src_y: i32,
    i_src_y_min: i32,
    i_src_y_max: i32,
    df_y_min: f64,
    df_y_max: f64,
) -> f64 {
    if i_src_y == i_src_y_min {
        if i_src_y_min + 1 == i_src_y_max {
            1.0
        } else {
            1.0 - (df_y_min - f64::from(i_src_y_min))
        }
    } else if i_src_y + 1 == i_src_y_max {
        1.0 - (f64::from(i_src_y_max) - df_y_max)
    } else {
        1.0
    }
}

fn compute_weight(
    i_src_x: i32,
    df_weight_y: f64,
    i_src_x_min: i32,
    i_src_x_max: i32,
    df_x_min: f64,
    df_x_max: f64,
) -> f64 {
    if i_src_x == i_src_x_min {
        if i_src_x_min + 1 == i_src_x_max {
            df_weight_y
        } else {
            df_weight_y * (1.0 - (df_x_min - f64::from(i_src_x_min)))
        }
    } else if i_src_x + 1 == i_src_x_max {
        df_weight_y * (1.0 - (f64::from(i_src_x_max) - df_x_max))
    } else {
        df_weight_y
    }
}

fn round_to_working_type(value: f64, sample_type: crate::raster::RasterSampleType) -> f64 {
    match sample_type {
        crate::raster::RasterSampleType::Float32 | crate::raster::RasterSampleType::Float64 => {
            value
        }
        crate::raster::RasterSampleType::Signed8 => round_clamped(value, -128.0, 127.0),
        crate::raster::RasterSampleType::Unsigned8 => round_clamped(value, 0.0, 255.0),
        crate::raster::RasterSampleType::Signed16 => round_clamped(value, -32768.0, 32767.0),
        crate::raster::RasterSampleType::Unsigned16 => round_clamped(value, 0.0, 65535.0),
        crate::raster::RasterSampleType::Signed32 => {
            round_clamped(value, -2147483648.0, 2147483647.0)
        }
        crate::raster::RasterSampleType::Unsigned32 => round_clamped(value, 0.0, 4294967295.0),
    }
}

fn round_clamped(value: f64, min: f64, max: f64) -> f64 {
    if value < min {
        min
    } else if value > max {
        max
    } else {
        (value + 0.5).floor()
    }
}

/// Configuration for the multi-zoom shared single-pass terrain average scan.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SharedScanOptions {
    pub worker_count: usize,
    pub strip_target_bytes: usize,
    pub strip_max_bytes: usize,
    pub max_state_bytes: usize,
}

impl SharedScanOptions {
    pub(crate) fn with_workers(worker_count: usize) -> Self {
        Self {
            worker_count: worker_count.max(1),
            strip_target_bytes: SHARED_SCAN_STRIP_TARGET_BYTES,
            strip_max_bytes: SHARED_SCAN_STRIP_MAX_BYTES,
            max_state_bytes: SHARED_SCAN_MAX_STATE_BYTES,
        }
    }
}

/// Pre-planned average sampling entry for a single terrain tile.
pub(crate) enum PlannedAverageTile {
    Empty,
    Pooled,
    Shared(SharedAverageTile),
}

pub(crate) struct SharedAverageTile {
    pub key: usize,
    sample_type: crate::raster::RasterSampleType,
    no_data: Option<f64>,
    level: crate::raster::SamplingLevel,
    heightmap_len: usize,
    y_min: u32,
    y_max: u32,
    x_min: u32,
    x_max: u32,
    pixels: Vec<ActivePixel>,
}

struct ActivePixel {
    dst_index: u16,
    abs_x_min: u32,
    abs_x_max: u32,
    abs_y_min: u32,
    abs_y_max: u32,
    first_weight_y: f64,
    last_weight_y: f64,
    first_x_factor: f64,
    last_x_factor: f64,
    value: f64,
    total_weight: f64,
}

/// Returns true if a raster's base dimensions are large enough that a terrain
/// tile's source window may exceed `AVERAGE_READ_BUDGET_BYTES`.
pub(crate) fn may_exceed_average_budget(width: u32, height: u32) -> bool {
    let max_samples = (AVERAGE_READ_BUDGET_BYTES / AVERAGE_SAMPLE_BYTES) as u64;
    u64::from(width).saturating_mul(u64::from(height)) > max_samples
}

impl SharedAverageTile {
    pub(crate) fn y_min(&self) -> u32 {
        self.y_min
    }

    pub(crate) fn x_min(&self) -> u32 {
        self.x_min
    }

    fn state_bytes(&self) -> usize {
        self.pixels
            .len()
            .saturating_mul(std::mem::size_of::<ActivePixel>())
    }

    fn finalize(self) -> Vec<f64> {
        let mut heights = vec![round_to_working_type(0.0, self.sample_type); self.heightmap_len];
        for pixel in self.pixels {
            let value = if pixel.total_weight == 0.0 {
                0.0
            } else {
                pixel.value
            };
            heights[usize::from(pixel.dst_index)] = round_to_working_type(value, self.sample_type);
        }
        heights
    }
}

/// Classify a terrain tile as empty, pooled (fits within `AVERAGE_READ_BUDGET_BYTES`),
/// or eligible for the multi-zoom shared single-pass strip scan.
pub(crate) fn plan_average_tile(
    plan: TerrainSamplePlan,
    source: &dyn RasterSource,
    key: usize,
) -> Result<PlannedAverageTile, CtbError> {
    plan_average_tile_with_budget(plan, source, key, AVERAGE_READ_BUDGET_BYTES)
}

fn plan_average_tile_with_budget(
    plan: TerrainSamplePlan,
    source: &dyn RasterSource,
    key: usize,
    budget_bytes: usize,
) -> Result<PlannedAverageTile, CtbError> {
    let max_samples = budget_bytes / AVERAGE_SAMPLE_BYTES;
    if max_samples == 0 {
        return Err(CtbError::InvalidRasterWindow);
    }
    let target_ratio = 1.0 / source.metadata().transform.pixel_width;
    let level = source.sampling_level_for_ratio(target_ratio)?;
    let overlap = overlap_destination_transform(plan.bounds, plan.cell_width, plan.cell_height)?;
    let source_transform = &level.metadata.transform;
    let transform = |dst_x: f64, dst_y: f64| {
        if plan.target_crs == source.metadata().crs {
            Ok(dst_to_src(dst_x, dst_y, &overlap, source_transform))
        } else {
            let world_x = dst_x.mul_add(overlap.pixel_width, overlap.origin_x);
            let world_y = dst_y.mul_add(overlap.pixel_height, overlap.origin_y);
            let (source_x, source_y) = transform_warp_coordinate(
                world_x,
                world_y,
                &plan.target_crs,
                &source.metadata().crs,
            )?;
            Ok((
                source_transform.world_to_pixel_x(source_x),
                source_transform.world_to_pixel_y(source_y),
            ))
        }
    };
    let (src_x_off, src_y_off, src_x_size, src_y_size) = compute_source_window_with_transform(
        level.data_width,
        level.data_height,
        plan.warp_block_width,
        plan.warp_block_height,
        &transform,
    )?;
    if src_x_size == 0 || src_y_size == 0 {
        return Ok(PlannedAverageTile::Empty);
    }
    let width = usize::try_from(src_x_size).map_err(|_| CtbError::InvalidRasterWindow)?;
    let height = usize::try_from(src_y_size).map_err(|_| CtbError::InvalidRasterWindow)?;
    let count = width
        .checked_mul(height)
        .ok_or(CtbError::InvalidRasterWindow)?;
    if count <= max_samples {
        return Ok(PlannedAverageTile::Pooled);
    }

    let margin_x = average_margin(plan.warp_block_width as i32, src_x_size);
    let margin_y = average_margin(plan.warp_block_height as i32, src_y_size);
    let margin_x_f = f64::from(margin_x);
    let margin_y_f = f64::from(margin_y);
    let req_x = u32::try_from(src_x_off).map_err(|_| CtbError::InvalidRasterWindow)?;
    let req_y = u32::try_from(src_y_off).map_err(|_| CtbError::InvalidRasterWindow)?;
    let offset_x = f64::from(req_x);
    let offset_y = f64::from(req_y);
    let window_width_f =
        f64::from(u32::try_from(src_x_size).map_err(|_| CtbError::InvalidRasterWindow)?);
    let window_height_f =
        f64::from(u32::try_from(src_y_size).map_err(|_| CtbError::InvalidRasterWindow)?);

    let mut x1 = vec![0.0; plan.warp_block_width as usize];
    let mut y1 = vec![0.0; plan.warp_block_width as usize];
    let mut x2 = vec![0.0; plan.warp_block_width as usize];
    let mut y2 = vec![0.0; plan.warp_block_width as usize];
    let mut pixels = Vec::with_capacity(HEIGHTMAP_SAMPLE_COUNT);
    let mut tile_x_min = u32::MAX;
    let mut tile_x_max = 0_u32;
    let mut tile_y_min = u32::MAX;
    let mut tile_y_max = 0_u32;

    for row in 0..plan.heightmap_size {
        compute_average_line_coords_with_transform(
            &mut x1,
            &mut y1,
            &mut x2,
            &mut y2,
            f64::from(row),
            &transform,
        )?;
        for column in 0..plan.heightmap_size {
            let px1 = x1[column as usize];
            let py1 = y1[column as usize];
            let px2 = x2[column as usize];
            let py2 = y2[column as usize];
            if !(px1 - offset_x >= -margin_x_f
                && px2 - offset_x >= -margin_x_f
                && py1 - offset_y >= -margin_y_f
                && py2 - offset_y >= -margin_y_f
                && px1 - offset_x - window_width_f <= margin_x_f
                && px2 - offset_x - window_width_f <= margin_x_f
                && py1 - offset_y - window_height_f <= margin_y_f
                && py2 - offset_y - window_height_f <= margin_y_f)
            {
                continue;
            }
            let df_x_min = px1.min(px2) - offset_x;
            let df_x_max = px1.max(px2) - offset_x;
            let df_y_min = py1.min(py2) - offset_y;
            let df_y_max = py1.max(py2) - offset_y;
            if !(df_x_max > -COORD_EPS && df_x_min < window_width_f + COORD_EPS) {
                continue;
            }
            if !(df_y_max > -COORD_EPS && df_y_min < window_height_f + COORD_EPS) {
                continue;
            }
            let i_src_x_min = ((df_x_min + COORD_EPS).max(0.0)).floor() as i32;
            let mut i_src_x_max = ((df_x_max - COORD_EPS).ceil().min(window_width_f)) as i32;
            if i_src_x_min == i_src_x_max && f64::from(i_src_x_max) < window_width_f {
                i_src_x_max += 1;
            }
            let i_src_y_min = ((df_y_min + COORD_EPS).max(0.0)).floor() as i32;
            let mut i_src_y_max = ((df_y_max - COORD_EPS).ceil().min(window_height_f)) as i32;
            if i_src_y_min == i_src_y_max && f64::from(i_src_y_max) < window_height_f {
                i_src_y_max += 1;
            }
            let src_x_count = i_src_x_max - i_src_x_min;
            let src_y_count = i_src_y_max - i_src_y_min;
            if src_x_count <= 0 || src_y_count <= 0 {
                continue;
            }
            let first_weight_y =
                compute_weight_y(i_src_y_min, i_src_y_min, i_src_y_max, df_y_min, df_y_max);
            let last_weight_y = if src_y_count > 1 {
                compute_weight_y(
                    i_src_y_max - 1,
                    i_src_y_min,
                    i_src_y_max,
                    df_y_min,
                    df_y_max,
                )
            } else {
                0.0
            };
            let first_x_factor = compute_weight(
                i_src_x_min,
                1.0,
                i_src_x_min,
                i_src_x_max,
                df_x_min,
                df_x_max,
            );
            let last_x_factor = if src_x_count > 1 {
                compute_weight(
                    i_src_x_max - 1,
                    1.0,
                    i_src_x_min,
                    i_src_x_max,
                    df_x_min,
                    df_x_max,
                )
            } else {
                0.0
            };
            let abs_x_min = req_x
                .checked_add(u32::try_from(i_src_x_min).map_err(|_| CtbError::InvalidRasterWindow)?)
                .ok_or(CtbError::InvalidRasterWindow)?;
            let abs_x_max = req_x
                .checked_add(u32::try_from(i_src_x_max).map_err(|_| CtbError::InvalidRasterWindow)?)
                .ok_or(CtbError::InvalidRasterWindow)?;
            let abs_y_min = req_y
                .checked_add(u32::try_from(i_src_y_min).map_err(|_| CtbError::InvalidRasterWindow)?)
                .ok_or(CtbError::InvalidRasterWindow)?;
            let abs_y_max = req_y
                .checked_add(u32::try_from(i_src_y_max).map_err(|_| CtbError::InvalidRasterWindow)?)
                .ok_or(CtbError::InvalidRasterWindow)?;
            let dst_index = u16::try_from(
                usize::try_from(row).map_err(|_| CtbError::InvalidRasterWindow)?
                    * usize::try_from(plan.heightmap_size)
                        .map_err(|_| CtbError::InvalidRasterWindow)?
                    + usize::try_from(column).map_err(|_| CtbError::InvalidRasterWindow)?,
            )
            .map_err(|_| CtbError::InvalidRasterWindow)?;
            tile_x_min = tile_x_min.min(abs_x_min);
            tile_x_max = tile_x_max.max(abs_x_max);
            tile_y_min = tile_y_min.min(abs_y_min);
            tile_y_max = tile_y_max.max(abs_y_max);
            pixels.push(ActivePixel {
                dst_index,
                abs_x_min,
                abs_x_max,
                abs_y_min,
                abs_y_max,
                first_weight_y,
                last_weight_y,
                first_x_factor,
                last_x_factor,
                value: 0.0,
                total_weight: 0.0,
            });
        }
    }

    let heightmap_len = usize::try_from(plan.heightmap_size)
        .ok()
        .and_then(|size| size.checked_mul(size))
        .ok_or(CtbError::InvalidRasterWindow)?;
    if pixels.is_empty() {
        return Ok(PlannedAverageTile::Empty);
    }
    Ok(PlannedAverageTile::Shared(SharedAverageTile {
        key,
        sample_type: level.metadata.sample_type,
        no_data: level.metadata.no_data,
        level,
        heightmap_len,
        y_min: tile_y_min,
        y_max: tile_y_max,
        x_min: tile_x_min,
        x_max: tile_x_max,
        pixels,
    }))
}

/// Execute a shared top-to-bottom strip scan over all `tiles`, invoking
/// `on_complete(key, heights)` as soon as each tile finishes its last source row.
pub(crate) fn execute_shared_average_scan(
    source: &dyn RasterSource,
    mut tiles: Vec<SharedAverageTile>,
    options: SharedScanOptions,
    mut on_complete: impl FnMut(usize, Vec<f64>) -> Result<(), CtbError>,
) -> Result<(), CtbError> {
    if tiles.is_empty() {
        return Ok(());
    }
    let worker_count = options.worker_count.max(1);
    let strip_target_bytes = options.strip_target_bytes.max(8);
    let strip_max_bytes = options.strip_max_bytes.max(strip_target_bytes);
    let max_state_bytes = options
        .max_state_bytes
        .max(std::mem::size_of::<ActivePixel>());

    while !tiles.is_empty() {
        let mut batch = Vec::new();
        let mut remaining = Vec::new();
        let mut batch_state_bytes = 0_usize;
        let first_level = tiles[0].level.clone();
        for tile in tiles {
            let tile_bytes = tile.state_bytes();
            let same_level = tile.level == first_level;
            if batch.is_empty()
                || (same_level && batch_state_bytes.saturating_add(tile_bytes) <= max_state_bytes)
            {
                batch_state_bytes = batch_state_bytes.saturating_add(tile_bytes);
                batch.push(tile);
            } else {
                remaining.push(tile);
            }
        }
        tiles = remaining;
        execute_shared_average_batch(
            source,
            &first_level,
            batch,
            worker_count,
            strip_target_bytes,
            strip_max_bytes,
            &mut on_complete,
        )?;
    }
    Ok(())
}

fn execute_shared_average_batch(
    source: &dyn RasterSource,
    level: &crate::raster::SamplingLevel,
    mut batch: Vec<SharedAverageTile>,
    worker_count: usize,
    strip_target_bytes: usize,
    strip_max_bytes: usize,
    on_complete: &mut impl FnMut(usize, Vec<f64>) -> Result<(), CtbError>,
) -> Result<(), CtbError> {
    let sample_bytes = source.sampling_sample_bytes(level).max(1);
    let block_height = source
        .preferred_block_size(level)
        .map(|(_, height)| height.max(1))
        .unwrap_or(128);
    let mut y = match batch.iter().map(|tile| tile.y_min).min() {
        Some(y) => y,
        None => return Ok(()),
    };
    let end_y = batch.iter().map(|tile| tile.y_max).max().unwrap_or(y);

    while y < end_y && !batch.is_empty() {
        let Some(next_y) = batch
            .iter()
            .filter(|tile| tile.y_max > y)
            .map(|tile| tile.y_min.max(y))
            .min()
        else {
            break;
        };
        if next_y > y {
            y = next_y;
        }

        // Compute the x-span of tiles starting at or already active at `y`.
        let mut span_x_min = u32::MAX;
        let mut span_x_max = 0_u32;
        for tile in &batch {
            if tile.y_min <= y && tile.y_max > y {
                span_x_min = span_x_min.min(tile.x_min);
                span_x_max = span_x_max.max(tile.x_max);
            }
        }
        if span_x_min >= span_x_max {
            break;
        }

        let span_width =
            usize::try_from(span_x_max - span_x_min).map_err(|_| CtbError::InvalidRasterWindow)?;
        let row_bytes = span_width
            .checked_mul(sample_bytes)
            .ok_or(CtbError::InvalidRasterWindow)?;
        let max_rows_target = strip_target_bytes / row_bytes.max(1);
        let max_rows_hard = strip_max_bytes / row_bytes.max(1);

        let (strip_rows, split_horizontal) = if max_rows_hard == 0 {
            (1_u32, true)
        } else {
            let aligned_remaining = block_height - (y % block_height);
            let rows = if aligned_remaining as usize <= max_rows_hard {
                // Fit one or more aligned block rows within the target/hard cap.
                let full_blocks = (max_rows_target / block_height as usize).max(1);
                let desired = aligned_remaining
                    .saturating_add(
                        u32::try_from(full_blocks.saturating_sub(1))
                            .unwrap_or(u32::MAX)
                            .saturating_mul(block_height),
                    )
                    .min(u32::try_from(max_rows_hard).unwrap_or(u32::MAX));
                desired.max(aligned_remaining)
            } else {
                u32::try_from(max_rows_target.max(1))
                    .unwrap_or(u32::MAX)
                    .min(u32::try_from(max_rows_hard).unwrap_or(u32::MAX))
            };
            (rows.max(1), false)
        };

        let mut strip_end_y = y.saturating_add(strip_rows).min(end_y);
        // Re-check x-span if additional tiles become active inside [y, strip_end_y).
        if !split_horizontal {
            let mut expanded_x_min = span_x_min;
            let mut expanded_x_max = span_x_max;
            for tile in &batch {
                if tile.y_min < strip_end_y && tile.y_max > y {
                    expanded_x_min = expanded_x_min.min(tile.x_min);
                    expanded_x_max = expanded_x_max.max(tile.x_max);
                }
            }
            let expanded_width = usize::try_from(expanded_x_max - expanded_x_min)
                .map_err(|_| CtbError::InvalidRasterWindow)?;
            if expanded_width
                .saturating_mul(sample_bytes)
                .saturating_mul(usize::try_from(strip_end_y - y).unwrap_or(usize::MAX))
                <= strip_max_bytes
            {
                span_x_min = expanded_x_min;
                span_x_max = expanded_x_max;
            } else if let Some(first_new_y) = batch
                .iter()
                .filter(|tile| tile.y_min > y && tile.y_min < strip_end_y)
                .map(|tile| tile.y_min)
                .min()
            {
                strip_end_y = first_new_y;
            }
        }

        let chunk_width = if split_horizontal {
            let max_cols = (strip_target_bytes / sample_bytes).max(1);
            u32::try_from(max_cols)
                .unwrap_or(u32::MAX)
                .min(span_x_max - span_x_min)
        } else {
            span_x_max - span_x_min
        };

        let mut chunk_x = span_x_min;
        while chunk_x < span_x_max {
            let chunk_end_x = chunk_x.saturating_add(chunk_width).min(span_x_max);
            let has_active_pixels = batch.iter().any(|tile| {
                tile.y_min < strip_end_y
                    && tile.y_max > y
                    && tile.x_min < chunk_end_x
                    && tile.x_max > chunk_x
            });
            if has_active_pixels {
                let request = crate::raster::WindowRequest {
                    x: chunk_x,
                    y,
                    width: chunk_end_x - chunk_x,
                    height: strip_end_y - y,
                    overview: level.level,
                };
                let window = source.read_sampling_window(level, request)?;
                AverageWindow::new(&window)?;
                accumulate_window_into_tiles(
                    &window,
                    chunk_x,
                    y,
                    chunk_end_x,
                    strip_end_y,
                    &mut batch,
                    worker_count,
                );
            }
            chunk_x = chunk_end_x;
        }

        // Finalize any tiles whose last required source row has been processed.
        let mut still_active = Vec::with_capacity(batch.len());
        for tile in batch {
            if tile.y_max <= strip_end_y {
                let key = tile.key;
                let heights = tile.finalize();
                on_complete(key, heights)?;
            } else {
                still_active.push(tile);
            }
        }
        batch = still_active;
        y = strip_end_y;
    }
    Ok(())
}

fn accumulate_window_into_tiles(
    window: &RasterWindow,
    strip_x: u32,
    strip_y: u32,
    strip_end_x: u32,
    strip_end_y: u32,
    batch: &mut [SharedAverageTile],
    worker_count: usize,
) {
    let stride = window.request.width as usize;
    match &window.samples {
        crate::raster::RasterSamples::Signed16(values) => {
            accumulate_with_reader(
                batch,
                worker_count,
                strip_x,
                strip_y,
                strip_end_x,
                strip_end_y,
                stride,
                |idx| f64::from(values[idx]),
            );
        }
        crate::raster::RasterSamples::Signed16NativeBytes(bytes) => {
            let chunks = bytes.as_chunks::<2>().0;
            accumulate_with_reader(
                batch,
                worker_count,
                strip_x,
                strip_y,
                strip_end_x,
                strip_end_y,
                stride,
                |idx| f64::from(i16::from_ne_bytes(chunks[idx])),
            );
        }
        crate::raster::RasterSamples::Float32(values) => {
            accumulate_with_reader(
                batch,
                worker_count,
                strip_x,
                strip_y,
                strip_end_x,
                strip_end_y,
                stride,
                |idx| f64::from(values[idx]),
            );
        }
        crate::raster::RasterSamples::Float32NativeBytes(bytes) => {
            let chunks = bytes.as_chunks::<4>().0;
            accumulate_with_reader(
                batch,
                worker_count,
                strip_x,
                strip_y,
                strip_end_x,
                strip_end_y,
                stride,
                |idx| f64::from(f32::from_ne_bytes(chunks[idx])),
            );
        }
        crate::raster::RasterSamples::F64(values) => {
            accumulate_with_reader(
                batch,
                worker_count,
                strip_x,
                strip_y,
                strip_end_x,
                strip_end_y,
                stride,
                |idx| values[idx],
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn accumulate_with_reader<F>(
    batch: &mut [SharedAverageTile],
    worker_count: usize,
    strip_x: u32,
    strip_y: u32,
    strip_end_x: u32,
    strip_end_y: u32,
    stride: usize,
    sample_at: F,
) where
    F: Fn(usize) -> f64 + Sync,
{
    let active_tile_count = batch
        .iter()
        .filter(|tile| {
            tile.y_min < strip_end_y
                && tile.y_max > strip_y
                && tile.x_min < strip_end_x
                && tile.x_max > strip_x
        })
        .count();
    if active_tile_count == 0 {
        return;
    }

    if worker_count <= 1 {
        for tile in batch.iter_mut() {
            if tile.y_min < strip_end_y
                && tile.y_max > strip_y
                && tile.x_min < strip_end_x
                && tile.x_max > strip_x
            {
                let no_data = tile.no_data;
                for pixel in &mut tile.pixels {
                    accumulate_active_pixel(
                        pixel,
                        strip_x,
                        strip_y,
                        strip_end_x,
                        strip_end_y,
                        stride,
                        no_data,
                        &sample_at,
                    );
                }
            }
        }
        return;
    }

    if active_tile_count >= worker_count || active_tile_count > 1 {
        let mut active_indices = Vec::with_capacity(active_tile_count);
        for (idx, tile) in batch.iter().enumerate() {
            if tile.y_min < strip_end_y
                && tile.y_max > strip_y
                && tile.x_min < strip_end_x
                && tile.x_max > strip_x
            {
                active_indices.push(idx);
            }
        }
        // Only one tile or enough tiles to fill workers: parallelize across tiles.
        let workers = worker_count.min(active_indices.len());
        let chunk_size = active_indices.len().div_ceil(workers).max(1);
        std::thread::scope(|scope| {
            let mut remaining = batch;
            let mut prev_end = 0_usize;
            let mut group_start = 0_usize;
            while group_start < active_indices.len() {
                let group_end = (group_start + chunk_size).min(active_indices.len());
                let slice_end = active_indices[group_end - 1] + 1 - prev_end;
                let (head, tail) = remaining.split_at_mut(slice_end);
                let indices = &active_indices[group_start..group_end];
                let base = prev_end;
                let reader = &sample_at;
                scope.spawn(move || {
                    for &global_idx in indices {
                        let tile = &mut head[global_idx - base];
                        let no_data = tile.no_data;
                        for pixel in &mut tile.pixels {
                            accumulate_active_pixel(
                                pixel,
                                strip_x,
                                strip_y,
                                strip_end_x,
                                strip_end_y,
                                stride,
                                no_data,
                                reader,
                            );
                        }
                    }
                });
                prev_end += slice_end;
                remaining = tail;
                group_start = group_end;
            }
        });
        return;
    }

    // Single active tile: parallelize across its pixels when large enough.
    for tile in batch.iter_mut() {
        if !(tile.y_min < strip_end_y
            && tile.y_max > strip_y
            && tile.x_min < strip_end_x
            && tile.x_max > strip_x)
        {
            continue;
        }
        let no_data = tile.no_data;
        if tile.pixels.len() < SHARED_SCAN_PARALLEL_PIXEL_THRESHOLD {
            for pixel in &mut tile.pixels {
                accumulate_active_pixel(
                    pixel,
                    strip_x,
                    strip_y,
                    strip_end_x,
                    strip_end_y,
                    stride,
                    no_data,
                    &sample_at,
                );
            }
            continue;
        }
        let chunk_size = tile.pixels.len().div_ceil(worker_count).max(1);
        std::thread::scope(|scope| {
            for pixel_chunk in tile.pixels.chunks_mut(chunk_size) {
                let reader = &sample_at;
                scope.spawn(move || {
                    for pixel in pixel_chunk {
                        accumulate_active_pixel(
                            pixel,
                            strip_x,
                            strip_y,
                            strip_end_x,
                            strip_end_y,
                            stride,
                            no_data,
                            reader,
                        );
                    }
                });
            }
        });
    }
}

#[allow(clippy::too_many_arguments)]
#[inline]
fn accumulate_active_pixel<F>(
    pixel: &mut ActivePixel,
    strip_x: u32,
    strip_y: u32,
    strip_end_x: u32,
    strip_end_y: u32,
    stride: usize,
    no_data: Option<f64>,
    sample_at: &F,
) where
    F: Fn(usize) -> f64,
{
    let y_start = pixel.abs_y_min.max(strip_y);
    let y_end = pixel.abs_y_max.min(strip_end_y);
    let x_start = pixel.abs_x_min.max(strip_x);
    let x_end = pixel.abs_x_max.min(strip_end_x);
    if y_start >= y_end || x_start >= x_end {
        return;
    }

    let first_abs_y = pixel.abs_y_min;
    let last_abs_y = pixel.abs_y_max - 1;
    let first_abs_x = pixel.abs_x_min;
    let last_abs_x = pixel.abs_x_max - 1;
    let single_x = pixel.abs_x_min + 1 == pixel.abs_x_max;

    let mut value = pixel.value;
    let mut total_weight = pixel.total_weight;

    for abs_y in y_start..y_end {
        let df_weight_y = if abs_y == first_abs_y {
            pixel.first_weight_y
        } else if abs_y == last_abs_y {
            pixel.last_weight_y
        } else {
            1.0
        };
        let row_offset = (abs_y - strip_y) as usize * stride;

        let mut x = x_start;
        if x == first_abs_x {
            let w = if single_x {
                df_weight_y
            } else {
                df_weight_y * pixel.first_x_factor
            };
            if w > 0.0 {
                let sample = sample_at(row_offset + (x - strip_x) as usize);
                if sample.is_finite() && no_data.is_none_or(|nd| nd != sample) {
                    total_weight += w;
                    let ratio = w / total_weight;
                    value = ratio.mul_add(sample - value, value);
                }
            }
            x += 1;
        }

        let mid_end = x_end.min(last_abs_x);
        if x < mid_end && df_weight_y > 0.0 {
            let local_start = row_offset + (x - strip_x) as usize;
            let local_end = row_offset + (mid_end - strip_x) as usize;
            for idx in local_start..local_end {
                let sample = sample_at(idx);
                if sample.is_finite() && no_data.is_none_or(|nd| nd != sample) {
                    total_weight += df_weight_y;
                    let ratio = df_weight_y / total_weight;
                    value = ratio.mul_add(sample - value, value);
                }
            }
            x = mid_end;
        }

        if x < x_end && x == last_abs_x && !single_x {
            let w = df_weight_y * pixel.last_x_factor;
            if w > 0.0 {
                let sample = sample_at(row_offset + (x - strip_x) as usize);
                if sample.is_finite() && no_data.is_none_or(|nd| nd != sample) {
                    total_weight += w;
                    let ratio = w / total_weight;
                    value = ratio.mul_add(sample - value, value);
                }
            }
        }
    }

    pixel.value = value;
    pixel.total_weight = total_weight;
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use crate::{
        CtbError,
        cache::CachedRasterSource,
        raster::{
            AffineTransform, Crs, RasterMetadata, RasterSampleType, RasterWindow, WindowRequest,
        },
    };

    use super::*;
    use crate::sampling::sample_with_footprint;

    /// Records the actual sampling reads and rejects over-budget requests before
    /// allocating. The supplied level can deliberately use overview coordinates
    /// with base-dataset read dimensions, just like GeoTiffRasterSource.
    struct RecordingRaster {
        raster: VariableRaster,
        level: crate::raster::SamplingLevel,
        requests: std::sync::Mutex<Vec<WindowRequest>>,
        budget_bytes: usize,
        fail_after: Option<usize>,
        truncate: bool,
        native_bytes: bool,
    }

    impl RasterSource for RecordingRaster {
        fn metadata(&self) -> &RasterMetadata {
            &self.raster.metadata
        }
        fn overview_count(&self) -> u16 {
            1
        }
        fn sampling_level_for_ratio(
            &self,
            _: f64,
        ) -> Result<crate::raster::SamplingLevel, CtbError> {
            Ok(self.level.clone())
        }
        fn read_window(&self, _: WindowRequest) -> Result<RasterWindow, CtbError> {
            panic!("average sampling must use read_sampling_window")
        }
        fn read_sampling_window(
            &self,
            level: &crate::raster::SamplingLevel,
            request: WindowRequest,
        ) -> Result<RasterWindow, CtbError> {
            assert_eq!(level, &self.level);
            assert_eq!(request.overview, level.level);
            assert!(
                u64::from(request.width) * u64::from(request.height) * 8
                    <= self.budget_bytes as u64
            );
            let mut requests = self
                .requests
                .lock()
                .expect("test request lock is not poisoned");
            if self.fail_after == Some(requests.len()) {
                return Err(CtbError::RasterRead("injected batch read failure".into()));
            }
            requests.push(request);
            let mut window = self.raster.read_window(request)?;
            let mut samples = window.samples.into_f64();
            if self.truncate {
                samples.pop();
            }
            window.samples = match (level.metadata.sample_type, self.native_bytes) {
                (RasterSampleType::Float32, false) => crate::raster::RasterSamples::Float32(
                    samples.into_iter().map(|v| v as f32).collect(),
                ),
                (RasterSampleType::Signed16, false) => crate::raster::RasterSamples::Signed16(
                    samples.into_iter().map(|v| v as i16).collect(),
                ),
                (RasterSampleType::Float32, true) => {
                    crate::raster::RasterSamples::Float32NativeBytes(
                        samples
                            .into_iter()
                            .flat_map(|v| (v as f32).to_ne_bytes())
                            .collect(),
                    )
                }
                (RasterSampleType::Signed16, true) => {
                    crate::raster::RasterSamples::Signed16NativeBytes(
                        samples
                            .into_iter()
                            .flat_map(|v| (v as i16).to_ne_bytes())
                            .collect(),
                    )
                }
                _ => samples.into(),
            };
            Ok(window)
        }
    }

    fn recording_raster(metadata: RasterMetadata) -> RecordingRaster {
        let count = metadata.width as usize * metadata.height as usize;
        let samples = (0..count)
            .map(|i| match i % 19 {
                0 => -9999.0,
                1 => f64::NAN,
                2 => f64::INFINITY,
                3 => f64::NEG_INFINITY,
                _ => ((i * 7919 % 20000) as f64 - 10000.0) / 8.0,
            })
            .collect();
        RecordingRaster {
            level: crate::raster::SamplingLevel {
                level: 0,
                data_width: metadata.width,
                data_height: metadata.height,
                metadata: metadata.clone(),
            },
            raster: VariableRaster { metadata, samples },
            requests: Default::default(),
            budget_bytes: usize::MAX,
            fail_after: None,
            truncate: false,
            native_bytes: false,
        }
    }

    fn assert_bounded_matches_pooled(
        plan: TerrainSamplePlan,
        source: &mut RecordingRaster,
    ) -> Result<(), CtbError> {
        let level = source.sampling_level_for_ratio(1.0)?;
        source.budget_bytes = usize::MAX;
        let expected = plan.sample_heights(source, ResamplingMethod::Average)?;
        assert!(expected.iter().any(|v| *v != 0.0));
        assert_eq!(source.requests.lock().unwrap().len(), 1);
        for budget in [8, 24, 56, 256, 4096] {
            source.budget_bytes = budget;
            source.requests.lock().unwrap().clear();
            let actual = plan.sample_average_with_budget(source, &level, budget)?;
            assert_eq!(
                actual.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                expected.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                "budget {budget}"
            );
            assert!(!source.requests.lock().unwrap().is_empty());
        }
        Ok(())
    }

    #[test]
    fn bounded_average_matches_pooled_typed_samples_and_overview_coordinates()
    -> Result<(), CtbError> {
        let plan = TerrainSamplePlan::new(
            GlobalGeodeticGrid::new(65)?,
            TileCoord {
                zoom: 0,
                x: 0,
                y: 0,
            },
        )?;
        for sample_type in [
            RasterSampleType::Float32,
            RasterSampleType::Signed16,
            RasterSampleType::Float64,
        ] {
            for no_data in [None, Some(-9999.0)] {
                for native_bytes in [false, true] {
                    for overview in [false, true] {
                        let mut source = recording_raster(RasterMetadata {
                            width: 193,
                            height: 149,
                            band_count: 1,
                            crs: Crs::Epsg4326,
                            transform: AffineTransform::north_up(-179.75, 89.75, 0.95, -1.23)?,
                            no_data,
                            sample_type,
                        });
                        source.native_bytes = native_bytes;
                        if overview {
                            source.level.metadata.width = 97;
                            source.level.metadata.height = 75;
                            source.level.metadata.transform.pixel_width *= 2.0;
                            source.level.metadata.transform.pixel_height *= 2.0;
                            // Deliberately keep level 0 and base read dimensions:
                            // the existing GeoTIFF overview path does the same.
                        }
                        assert_bounded_matches_pooled(plan, &mut source)?;
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn bounded_average_matches_pooled_projected_and_cross_crs() -> Result<(), CtbError> {
        let mercator = TerrainSamplePlan::from_grid(
            &crate::grid::GlobalMercatorGrid::new(256)?,
            TileCoord {
                zoom: 0,
                x: 0,
                y: 0,
            },
        )?;
        let mut source = recording_raster(RasterMetadata {
            width: 193,
            height: 149,
            band_count: 1,
            crs: Crs::Epsg3857,
            transform: AffineTransform::north_up(
                -20_037_508.342_789_244,
                20_037_508.342_789_244,
                40_075_016.685_578_49 / 193.0,
                -40_075_016.685_578_49 / 149.0,
            )?,
            no_data: Some(-9999.0),
            sample_type: RasterSampleType::Float32,
        });
        assert_bounded_matches_pooled(mercator, &mut source)?;
        let geodetic = TerrainSamplePlan::new(
            GlobalGeodeticGrid::new(65)?,
            TileCoord {
                zoom: 6,
                x: 62,
                y: 32,
            },
        )?;
        let mut source = recording_raster(RasterMetadata {
            width: 193,
            height: 149,
            band_count: 1,
            crs: Crs::Epsg(32630),
            transform: AffineTransform::north_up(400_000.0, 100_000.0, 1300.0, -1700.0)?,
            no_data: Some(-9999.0),
            sample_type: RasterSampleType::Float32,
        });
        // Also exercise nonzero overview indices passed through unchanged.
        source.level.level = 1;
        assert_bounded_matches_pooled(geodetic, &mut source)
    }

    #[test]
    fn bounded_average_splits_rows_and_columns_without_changing_edge_weights()
    -> Result<(), CtbError> {
        let mut source = recording_raster(RasterMetadata {
            width: 23,
            height: 17,
            band_count: 1,
            crs: Crs::Epsg4326,
            transform: AffineTransform::north_up(0.0, 0.0, 1.0, -1.0)?,
            no_data: Some(-9999.0),
            sample_type: RasterSampleType::Float64,
        });
        // Nonzero pooled origin, fractional weights, reversed corners, clipping,
        // margin rejection and degenerate/empty footprints.
        let request = WindowRequest {
            x: 2,
            y: 3,
            width: 19,
            height: 12,
            overview: 0,
        };
        let pooled = source.read_sampling_window(&source.level, request)?;
        let window = AverageWindow::new(&pooled)?.with_no_data(Some(-9999.0));
        for coords in [
            (2.2, 3.7, 20.4, 14.6),
            (20.4, 14.6, 2.2, 3.7),
            (1.5, 2.9, 21.4, 15.1),
            (-20.0, 3.0, -10.0, 7.0),
            (2.2, 4.3, 2.2, 4.3),
            (21.0, 15.0, 21.0, 15.0),
        ] {
            let expected =
                sample_average_pixel(&window, coords.0, coords.1, coords.2, coords.3, 2, 2)?;
            for budget in [8, 24, 19 * 8, 19 * 3 * 8] {
                source.budget_bytes = budget;
                source.requests.lock().unwrap().clear();
                let bounded = AverageWindow {
                    offset_x: 2.0,
                    offset_y: 3.0,
                    width_f64: 19.0,
                    height_f64: 12.0,
                    no_data: Some(-9999.0),
                    data: AverageData::Bounded {
                        source: &source,
                        level: &source.level,
                        request,
                        max_samples: budget / 8,
                    },
                };
                let actual =
                    sample_average_pixel(&bounded, coords.0, coords.1, coords.2, coords.3, 2, 2)?;
                assert_eq!(actual.to_bits(), expected.to_bits());
                let requests = source.requests.lock().unwrap();
                for pair in requests.windows(2) {
                    assert!(
                        pair[1].y > pair[0].y || (pair[1].y == pair[0].y && pair[1].x > pair[0].x)
                    );
                }
                if coords.0 == 2.2 && coords.2 == 20.4 {
                    if budget < 19 * 8 {
                        assert!(requests.iter().all(|r| r.height == 1));
                        assert!(requests.iter().any(|r| r.x > request.x));
                    } else {
                        assert!(requests.iter().any(|r| r.height > 1) || budget == 19 * 8);
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn bounded_average_propagates_read_errors_and_rejects_short_buffers() -> Result<(), CtbError> {
        let plan = TerrainSamplePlan::new(
            GlobalGeodeticGrid::new(65)?,
            TileCoord {
                zoom: 0,
                x: 0,
                y: 0,
            },
        )?;
        let mut source = recording_raster(RasterMetadata {
            width: 193,
            height: 149,
            band_count: 1,
            crs: Crs::Epsg4326,
            transform: AffineTransform::north_up(-180.0, 90.0, 1.0, -1.0)?,
            no_data: None,
            sample_type: RasterSampleType::Float32,
        });
        source.budget_bytes = 8;
        source.fail_after = Some(2);
        let error = plan
            .sample_average_with_budget(&source, &source.level, 8)
            .unwrap_err();
        assert!(error.to_string().contains("injected batch read failure"));
        assert_eq!(source.requests.lock().unwrap().len(), 2);
        source.fail_after = None;
        source.truncate = true;
        let error = plan
            .sample_average_with_budget(&source, &source.level, 8)
            .unwrap_err();
        assert!(error.to_string().contains("expected 1"));
        assert!(
            plan.sample_average_with_budget(&source, &source.level, 7)
                .is_err()
        );
        Ok(())
    }

    struct TestRaster {
        metadata: RasterMetadata,
    }

    impl RasterSource for TestRaster {
        fn metadata(&self) -> &RasterMetadata {
            &self.metadata
        }

        fn overview_count(&self) -> u16 {
            0
        }

        fn read_window(&self, request: WindowRequest) -> Result<RasterWindow, CtbError> {
            let value = f64::from(request.y * 2 + request.x);
            Ok(RasterWindow {
                request,
                samples: vec![value].into(),
            })
        }
    }

    struct ConstantRaster {
        metadata: RasterMetadata,
        value: f64,
    }

    #[derive(Clone)]
    struct VariableRaster {
        metadata: RasterMetadata,
        samples: Vec<f64>,
    }

    struct CountingRaster {
        metadata: RasterMetadata,
        value: f64,
        sampling_reads: Arc<AtomicUsize>,
    }

    struct GeoTiffWindowRaster {
        metadata: RasterMetadata,
    }

    impl RasterSource for ConstantRaster {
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

    impl RasterSource for VariableRaster {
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
            let source_width = self.metadata.width as usize;
            let mut samples = Vec::with_capacity(count);
            for row in request.y..request.y + request.height {
                for column in request.x..request.x + request.width {
                    let index = row as usize * source_width + column as usize;
                    samples.push(
                        self.samples
                            .get(index)
                            .copied()
                            .ok_or(CtbError::InvalidRasterWindow)?,
                    );
                }
            }
            Ok(RasterWindow {
                request,
                samples: samples.into(),
            })
        }
    }

    impl RasterSource for CountingRaster {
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

        fn read_sampling_window(
            &self,
            _level: &crate::raster::SamplingLevel,
            request: WindowRequest,
        ) -> Result<RasterWindow, CtbError> {
            self.sampling_reads.fetch_add(1, Ordering::SeqCst);
            self.read_window(request)
        }
    }

    impl RasterSource for GeoTiffWindowRaster {
        fn metadata(&self) -> &RasterMetadata {
            &self.metadata
        }

        fn overview_count(&self) -> u16 {
            0
        }

        fn read_window(&self, request: WindowRequest) -> Result<RasterWindow, CtbError> {
            // GeoTiffRasterSource::validate_window rejects empty windows before
            // reading; the warp path must therefore avoid issuing them.
            if request.width == 0 || request.height == 0 {
                return Err(CtbError::InvalidRasterWindow);
            }
            let width =
                usize::try_from(request.width).map_err(|_| CtbError::InvalidRasterWindow)?;
            let height =
                usize::try_from(request.height).map_err(|_| CtbError::InvalidRasterWindow)?;
            let count = width
                .checked_mul(height)
                .ok_or(CtbError::InvalidRasterWindow)?;
            Ok(RasterWindow {
                request,
                samples: vec![0.0; count].into(),
            })
        }
    }

    #[test]
    fn neighbouring_tiles_share_east_west_and_north_south_samples() -> Result<(), CtbError> {
        let grid = GlobalGeodeticGrid::new(65)?;
        let west = TerrainSamplePlan::new(
            grid,
            TileCoord {
                zoom: 0,
                x: 0,
                y: 0,
            },
        )?;
        let east = TerrainSamplePlan::new(
            grid,
            TileCoord {
                zoom: 0,
                x: 1,
                y: 0,
            },
        )?;
        // FMA-contracted tile_bounds means adjacent edges differ by ~4.4e-15.
        let wx_west = west
            .sample(0, 64)
            .ok_or(CtbError::InvalidRasterWindow)?
            .world_x;
        let wx_east = east
            .sample(0, 0)
            .ok_or(CtbError::InvalidRasterWindow)?
            .world_x;
        assert!((wx_west - wx_east).abs() < 1e-10);

        let south = TerrainSamplePlan::new(
            grid,
            TileCoord {
                zoom: 1,
                x: 0,
                y: 0,
            },
        )?;
        let north = TerrainSamplePlan::new(
            grid,
            TileCoord {
                zoom: 1,
                x: 0,
                y: 1,
            },
        )?;
        let wy_south = south
            .sample(0, 0)
            .ok_or(CtbError::InvalidRasterWindow)?
            .world_y;
        let wy_north = north
            .sample(64, 0)
            .ok_or(CtbError::InvalidRasterWindow)?
            .world_y;
        assert!((wy_south - wy_north).abs() < 1e-10);
        Ok(())
    }

    #[test]
    fn terrain_plan_rejects_grids_smaller_than_the_heightmap() -> Result<(), CtbError> {
        let tile = TileCoord {
            zoom: 0,
            x: 0,
            y: 0,
        };
        assert_eq!(
            TerrainSamplePlan::new(GlobalGeodeticGrid::new(64)?, tile),
            Err(CtbError::InvalidTileSize(64))
        );
        let grid = crate::grid::GlobalMercatorGrid::new(32)?;
        assert_eq!(
            TerrainSamplePlan::from_grid(&grid, tile),
            Err(CtbError::InvalidTileSize(32))
        );
        Ok(())
    }

    #[test]
    fn heightmap_size_is_always_65_regardless_of_grid_tile_size() -> Result<(), CtbError> {
        let geodetic = GlobalGeodeticGrid::new(65)?;
        let plan_geo = TerrainSamplePlan::new(
            geodetic,
            TileCoord {
                zoom: 0,
                x: 0,
                y: 0,
            },
        )?;
        assert_eq!(plan_geo.heightmap_size(), HEIGHTMAP_TILE_SIZE as u32);
        assert_eq!(plan_geo.warp_block_width, 65);
        assert_eq!(plan_geo.warp_block_height, 65);

        let mercator = crate::grid::GlobalMercatorGrid::new(256)?;
        let plan_merc = TerrainSamplePlan::from_grid(
            &mercator,
            TileCoord {
                zoom: 0,
                x: 0,
                y: 0,
            },
        )?;
        assert_eq!(plan_merc.heightmap_size(), HEIGHTMAP_TILE_SIZE as u32);
        assert_eq!(plan_merc.warp_block_width, 256);
        assert_eq!(plan_merc.warp_block_height, 128);
        Ok(())
    }

    #[test]
    fn matches_ctb_west_and_north_overlap_at_a_source_pixel_edge() -> Result<(), CtbError> {
        let source = TestRaster {
            metadata: RasterMetadata {
                width: 2,
                height: 2,
                band_count: 1,
                crs: Crs::Epsg4326,
                transform: AffineTransform::north_up(-1.0, 1.0, 1.0, -1.0)?,
                no_data: None,
                sample_type: RasterSampleType::Float64,
            },
        };
        let grid = GlobalGeodeticGrid::new(65)?;
        let plan = TerrainSamplePlan::new(
            grid,
            TileCoord {
                zoom: 0,
                x: 0,
                y: 0,
            },
        )?;

        let upper = plan.sample(32, 64).ok_or(CtbError::InvalidRasterWindow)?;
        let lower = plan.sample(33, 64).ok_or(CtbError::InvalidRasterWindow)?;
        assert_eq!(upper.footprint, Bounds::new(-2.8125, 0.0, 0.0, 2.8125)?);
        assert_eq!(lower.footprint, Bounds::new(-2.8125, -2.8125, 0.0, 0.0)?);
        assert_eq!(
            sample_with_footprint(
                &source,
                upper.world_x,
                upper.world_y,
                upper.footprint,
                ResamplingMethod::Average,
            )?,
            0.0,
        );
        assert_eq!(
            sample_with_footprint(
                &source,
                lower.world_x,
                lower.world_y,
                lower.footprint,
                ResamplingMethod::Average,
            )?,
            2.0,
        );
        Ok(())
    }

    #[test]
    fn overlap_destination_transform_matches_ctb() -> Result<(), CtbError> {
        let bounds = Bounds::new(-10.0, -5.0, 10.0, 5.0)?;
        assert_eq!(
            overlap_destination_transform(bounds, 2.0, 2.0)?,
            AffineTransform::north_up(-12.0, 7.0, 2.0, -2.0)?,
        );
        Ok(())
    }

    #[test]
    fn compute_source_window_matches_real_cog_oracle() -> Result<(), CtbError> {
        let grid = GlobalGeodeticGrid::new(65)?;
        let source_transform = AffineTransform::north_up(
            108.0 - 1.0 / 7200.0,
            23.0 + 1.0 / 7200.0,
            1.0 / 450.0,
            -1.0 / 450.0,
        )?;
        for (coord, expected) in [
            (
                TileCoord {
                    zoom: 0,
                    x: 1,
                    y: 0,
                },
                (0, 0, 3600, 3600),
            ),
            (
                TileCoord {
                    zoom: 1,
                    x: 3,
                    y: 1,
                },
                (0, 0, 3600, 3600),
            ),
            (
                TileCoord {
                    zoom: 2,
                    x: 6,
                    y: 2,
                },
                (0, 0, 3600, 3600),
            ),
            (
                TileCoord {
                    zoom: 3,
                    x: 12,
                    y: 5,
                },
                (0, 0, 2026, 226),
            ),
            (
                TileCoord {
                    zoom: 4,
                    x: 25,
                    y: 10,
                },
                (0, 0, 2026, 226),
            ),
            (
                TileCoord {
                    zoom: 5,
                    x: 51,
                    y: 20,
                },
                (0, 0, 2026, 226),
            ),
            (
                TileCoord {
                    zoom: 6,
                    x: 102,
                    y: 40,
                },
                (0, 0, 760, 226),
            ),
            (
                TileCoord {
                    zoom: 9,
                    x: 819,
                    y: 321,
                },
                (0, 0, 127, 67),
            ),
            (
                TileCoord {
                    zoom: 9,
                    x: 820,
                    y: 321,
                },
                (124, 0, 161, 67),
            ),
            (
                TileCoord {
                    zoom: 9,
                    x: 821,
                    y: 321,
                },
                (282, 0, 162, 67),
            ),
            (
                TileCoord {
                    zoom: 9,
                    x: 822,
                    y: 321,
                },
                (440, 0, 162, 67),
            ),
            (
                TileCoord {
                    zoom: 14,
                    x: 26214,
                    y: 10194,
                },
                (0, 447, 4, 6),
            ),
        ] {
            let plan = TerrainSamplePlan::new(grid, coord)?;
            let overlap =
                overlap_destination_transform(plan.bounds, plan.cell_width, plan.cell_height)?;
            assert_eq!(
                compute_source_window(&overlap, &source_transform, 3600, 3600, 65, 65),
                expected,
            );
        }
        Ok(())
    }

    #[test]
    fn compute_source_window_keeps_interior_ninety_percent_window() -> Result<(), CtbError> {
        // P33 oracle: the old >90% shortcut expanded a fully interior source
        // footprint to the whole dataset, changing both the warp margin gate
        // and participating source samples.
        let overlap = AffineTransform::north_up(0.0, 5200.0, 1.0, -1.0)?;
        let source_transform = AffineTransform::north_up(0.0, 5_321.0, 1.0, -1.0)?;
        assert_eq!(
            compute_source_window(&overlap, &source_transform, 10_000, 5200, 5079, 5079),
            (0, 121, 5079, 5079),
        );
        Ok(())
    }

    #[test]
    fn compute_source_window_matches_mercator_vrt_block_oracle() -> Result<(), CtbError> {
        let grid = crate::grid::GlobalMercatorGrid::new(256)?;
        let plan = TerrainSamplePlan::from_grid(
            &grid,
            TileCoord {
                zoom: 0,
                x: 0,
                y: 0,
            },
        )?;
        let source_transform = AffineTransform::north_up(
            -20_037_508.342_789_244,
            20_037_508.342_789_244,
            55_659.745_396_636_79,
            -55_659.745_396_636_79,
        )?;
        let overlap =
            overlap_destination_transform(plan.bounds, plan.cell_width, plan.cell_height)?;
        let window = compute_source_window(
            &overlap,
            &source_transform,
            720,
            720,
            plan.warp_block_width,
            plan.warp_block_height,
        );
        assert_eq!(window, (0, 0, 720, 359));
        assert_eq!(average_margin(plan.warp_block_width as i32, window.2), 6);
        assert_eq!(average_margin(plan.warp_block_height as i32, window.3), 6);
        Ok(())
    }

    #[test]
    fn average_margin_matches_gdal_warp_scale() {
        for (destination_size, source_size, expected) in [
            (65, 3600, 112),
            (65, 2026, 64),
            (65, 226, 8),
            (65, 127, 4),
            (65, 67, 2),
            (65, 4, 2),
            (65, 6, 2),
            (65, 16, 2),
            (256, 720, 6),
            (128, 359, 6),
        ] {
            assert_eq!(average_margin(destination_size, source_size), expected,);
        }
        assert_eq!(average_margin(65, 65), 2);
    }

    #[test]
    fn margin_gate_rejects_pixels_outside_the_pooled_window() -> Result<(), CtbError> {
        let window = RasterWindow {
            request: WindowRequest {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
                overview: 0,
            },
            samples: vec![7.0].into(),
        };
        let source = AffineTransform::north_up(0.0, 0.0, 1.0, -1.0)?;
        let far = AffineTransform::north_up(10.0, 10.0, 1.0, -1.0)?;
        let (x1, y1) = dst_to_src(0.0, 0.0, &far, &source);
        let (x2, y2) = dst_to_src(1.0, 1.0, &far, &source);
        let average_window = AverageWindow::new(&window)?;
        assert_eq!(
            sample_average_pixel(&average_window, x1, y1, x2, y2, 2, 2)?,
            0.0,
        );
        let (x1, y1) = dst_to_src(0.0, 0.0, &source, &source);
        let (x2, y2) = dst_to_src(1.0, 1.0, &source, &source);
        assert_eq!(
            sample_average_pixel(&average_window, x1, y1, x2, y2, 2, 2)?,
            7.0,
        );
        Ok(())
    }

    #[test]
    fn average_weighted_incremental_loop_matches_gdal() -> Result<(), CtbError> {
        let window = RasterWindow {
            request: WindowRequest {
                x: 0,
                y: 0,
                width: 3,
                height: 3,
                overview: 0,
            },
            samples: vec![1.0, 2.0, 3.0, 10.0, 20.0, 30.0, 100.0, 200.0, 300.0].into(),
        };
        let source = AffineTransform::north_up(0.0, 0.0, 1.0, -1.0)?;
        let destination = AffineTransform::north_up(0.0, 0.0, 2.0, -2.0)?;
        let mut x1 = vec![0.0; 256];
        let mut y1 = vec![0.0; 256];
        let mut x2 = vec![0.0; 256];
        let mut y2 = vec![0.0; 256];
        compute_average_line_coords(
            &mut x1,
            &mut y1,
            &mut x2,
            &mut y2,
            0.25,
            &destination,
            &source,
        );
        // A real VRT block scanline samples destination pixel edges at integer
        // column 0 (0..1), not at synthetic half-pixel offsets. The source
        // footprint is therefore (0,0.5)-(2,2.5), giving a weighted mean of
        // 45.375 for this 3x3 window.
        let average_window = AverageWindow::new(&window)?;
        let value = sample_average_pixel(&average_window, x1[0], y1[0], x2[0], y2[0], 2, 2)?;
        assert!((value - 45.375).abs() < 1e-12, "value was {value}");
        Ok(())
    }

    #[test]
    fn average_excludes_declared_nodata_and_keeps_gdal_order() -> Result<(), CtbError> {
        let window = RasterWindow {
            request: WindowRequest {
                x: 0,
                y: 0,
                width: 2,
                height: 2,
                overview: 0,
            },
            samples: vec![-9999.0, 100.0, f64::INFINITY, 200.0].into(),
        };
        let average_window = AverageWindow::new(&window)?.with_no_data(Some(-9999.0));

        let value = sample_average_pixel(&average_window, 0.0, 0.0, 2.0, 2.0, 2, 2)?;
        assert!((value - 150.0).abs() < 1e-12, "value was {value}");
        Ok(())
    }

    #[test]
    fn average_keeps_samples_near_declared_nodata() -> Result<(), CtbError> {
        let window = RasterWindow {
            request: WindowRequest {
                x: 0,
                y: 0,
                width: 2,
                height: 1,
                overview: 0,
            },
            samples: vec![-9999.0, -9998.9].into(),
        };
        let average_window = AverageWindow::new(&window)?.with_no_data(Some(-9999.0));

        let value = sample_average_pixel(&average_window, 0.0, 0.0, 2.0, 1.0, 2, 2)?;
        assert!((value - -9998.9).abs() < 1e-12, "value was {value}");
        Ok(())
    }

    #[test]
    fn average_without_nodata_keeps_existing_samples() -> Result<(), CtbError> {
        let window = RasterWindow {
            request: WindowRequest {
                x: 0,
                y: 0,
                width: 2,
                height: 2,
                overview: 0,
            },
            samples: vec![-9999.0, 100.0, f64::INFINITY, 200.0].into(),
        };
        let average_window = AverageWindow::new(&window)?;

        let value = sample_average_pixel(&average_window, 0.0, 0.0, 2.0, 2.0, 2, 2)?;
        assert_eq!(value, -3233.0);
        Ok(())
    }

    #[test]
    fn compute_weight_functions_match_gdal_boundaries() {
        assert!((compute_weight_y(0, 0, 3, 0.2, 2.8) - 0.8).abs() < 1e-12);
        assert_eq!(compute_weight_y(1, 0, 3, 0.2, 2.8), 1.0);
        assert!((compute_weight_y(2, 0, 3, 0.2, 2.8) - 0.8).abs() < 1e-12);
        assert!((compute_weight(0, 0.5, 0, 3, 0.2, 2.8) - 0.4).abs() < 1e-12);
        assert_eq!(compute_weight(1, 0.5, 0, 3, 0.2, 2.8), 0.5);
        assert!((compute_weight(2, 0.5, 0, 3, 0.2, 2.8) - 0.4).abs() < 1e-12);
    }

    #[test]
    fn mercator_approx_line_coords_match_cpp_oracle() -> Result<(), CtbError> {
        let source = AffineTransform::north_up(
            -20_037_508.342_789_244,
            20_037_508.342_789_244,
            55_659.745_396_636_79,
            -55_659.745_396_636_79,
        )?;
        let destination = AffineTransform::north_up(
            -20_076_797.574_833_93,
            -9_979_464.939_349_936,
            39_289.232_044_684_795,
            -39_289.232_044_684_795,
        )?;
        let mut x1 = vec![0.0; 256];
        let mut y1 = vec![0.0; 256];
        let mut x2 = vec![0.0; 256];
        let mut y2 = vec![0.0; 256];
        compute_average_line_coords(
            &mut x1,
            &mut y1,
            &mut x2,
            &mut y2,
            46.0,
            &destination,
            &source,
        );
        assert_eq!(x1[49], 33.882_352_941_176_45);
        assert_eq!(y1[49], 571.764_705_882_352_9);
        assert_eq!(x2[49], 34.588_235_294_117_645);
        assert_eq!(y2[49], 572.470_588_235_294_1);
        Ok(())
    }

    #[test]
    fn average_pooled_path_reads_a_full_constant_source() -> Result<(), CtbError> {
        let source = ConstantRaster {
            metadata: RasterMetadata {
                width: 65,
                height: 65,
                band_count: 1,
                crs: Crs::Epsg4326,
                transform: AffineTransform::north_up(-180.0, 90.0, 360.0 / 65.0, -180.0 / 65.0)?,
                no_data: None,
                sample_type: RasterSampleType::Float64,
            },
            value: 100.0,
        };
        let grid = GlobalGeodeticGrid::new(65)?;
        let plan = TerrainSamplePlan::new(
            grid,
            TileCoord {
                zoom: 0,
                x: 0,
                y: 0,
            },
        )?;
        let heights = plan.sample_heights(&source, ResamplingMethod::Average)?;
        assert_eq!(heights.len(), HEIGHTMAP_TILE_SIZE * HEIGHTMAP_TILE_SIZE);
        assert!(heights.iter().all(|value| (*value - 100.0).abs() < 1e-12));
        Ok(())
    }

    #[test]
    fn nodata_only_average_window_returns_sea_level() -> Result<(), CtbError> {
        let source = VariableRaster {
            metadata: RasterMetadata {
                width: 65,
                height: 65,
                band_count: 1,
                crs: Crs::Epsg4326,
                transform: AffineTransform::north_up(-180.0, 90.0, 360.0 / 65.0, -180.0 / 65.0)?,
                no_data: Some(-9999.0),
                sample_type: RasterSampleType::Float32,
            },
            samples: vec![-9999.0; 65 * 65],
        };
        let grid = GlobalGeodeticGrid::new(65)?;
        let plan = TerrainSamplePlan::new(
            grid,
            TileCoord {
                zoom: 0,
                x: 0,
                y: 0,
            },
        )?;

        let heights = plan.sample_heights(&source, ResamplingMethod::Average)?;
        assert_eq!(heights.len(), HEIGHTMAP_SAMPLE_COUNT);
        assert!(heights.iter().all(|height| *height == 0.0));
        Ok(())
    }

    #[test]
    fn cached_and_direct_sources_match_nodata_sampling() -> Result<(), CtbError> {
        let metadata = RasterMetadata {
            width: 65,
            height: 65,
            band_count: 1,
            crs: Crs::Epsg4326,
            transform: AffineTransform::north_up(-180.0, 90.0, 360.0 / 65.0, -180.0 / 65.0)?,
            no_data: Some(-9999.0),
            sample_type: RasterSampleType::Float32,
        };
        let mut samples = vec![100.0; 65 * 65];
        samples[0] = -9999.0;
        let direct = VariableRaster {
            metadata: metadata.clone(),
            samples,
        };
        let cached = CachedRasterSource::new_with_nodata_cache(direct.clone(), 4, 16);

        let grid = GlobalGeodeticGrid::new(65)?;
        let plan = TerrainSamplePlan::new(
            grid,
            TileCoord {
                zoom: 0,
                x: 0,
                y: 0,
            },
        )?;
        let heights = plan.sample_heights(&direct, ResamplingMethod::Average)?;
        let cached_heights = plan.sample_heights(&cached, ResamplingMethod::Average)?;
        assert_eq!(heights, cached_heights);
        assert!(
            heights
                .iter()
                .all(|height| *height == 0.0 || (*height - 100.0).abs() < 1e-12)
        );
        Ok(())
    }

    #[test]
    fn average_cross_crs_reads_one_pooled_sampling_window() -> Result<(), CtbError> {
        let sampling_reads = Arc::new(AtomicUsize::new(0));
        let source = CountingRaster {
            metadata: RasterMetadata {
                width: 32,
                height: 32,
                band_count: 1,
                crs: Crs::Epsg(32630),
                transform: AffineTransform::north_up(400_000.0, 100_000.0, 8_000.0, -8_000.0)?,
                no_data: None,
                sample_type: RasterSampleType::Float64,
            },
            value: 9.0,
            sampling_reads: sampling_reads.clone(),
        };
        let grid = GlobalGeodeticGrid::new(65)?;
        let plan = TerrainSamplePlan::new(
            grid,
            TileCoord {
                zoom: 6,
                x: 62,
                y: 32,
            },
        )?;
        let heights = plan.sample_heights(&source, ResamplingMethod::Average)?;
        assert_eq!(heights.len(), HEIGHTMAP_TILE_SIZE * HEIGHTMAP_TILE_SIZE);
        assert_eq!(sampling_reads.load(Ordering::SeqCst), 1);
        assert!(heights.iter().any(|value| (*value - 9.0).abs() < 1e-12));
        assert!(
            heights
                .iter()
                .all(|value| *value == 0.0 || (*value - 9.0).abs() < 1e-12)
        );
        Ok(())
    }

    #[test]
    fn empty_average_window_returns_zeros_without_a_zero_read() -> Result<(), CtbError> {
        let source = GeoTiffWindowRaster {
            metadata: RasterMetadata {
                width: 65,
                height: 65,
                band_count: 1,
                crs: Crs::Epsg4326,
                transform: AffineTransform::north_up(-180.0, 90.0, 360.0 / 65.0, -180.0 / 65.0)?,
                no_data: None,
                sample_type: RasterSampleType::Float32,
            },
        };
        let grid = GlobalGeodeticGrid::new(65)?;
        let plan = TerrainSamplePlan::new(
            grid,
            TileCoord {
                zoom: 0,
                x: 0,
                y: 1,
            },
        )?;

        let heights = plan.sample_heights(&source, ResamplingMethod::Average)?;
        assert_eq!(heights.len(), HEIGHTMAP_SAMPLE_COUNT);
        assert!(heights.iter().all(|value| *value == 0.0));
        Ok(())
    }

    #[test]
    fn shared_scan_matches_single_tile_across_types_splits_and_threads() -> Result<(), CtbError> {
        let base_meta = RasterMetadata {
            width: 300,
            height: 260,
            band_count: 1,
            crs: Crs::Epsg4326,
            transform: AffineTransform::north_up(-10.0, 10.0, 20.0 / 300.0, -20.0 / 260.0)?,
            no_data: Some(-9999.0),
            sample_type: RasterSampleType::Float32,
        };
        let grid = GlobalGeodeticGrid::new(65)?;
        let plans = [
            TerrainSamplePlan::new(
                grid,
                TileCoord {
                    zoom: 2,
                    x: 3,
                    y: 2,
                },
            )?,
            TerrainSamplePlan::new(
                grid,
                TileCoord {
                    zoom: 3,
                    x: 7,
                    y: 4,
                },
            )?,
            TerrainSamplePlan::new(
                grid,
                TileCoord {
                    zoom: 4,
                    x: 15,
                    y: 8,
                },
            )?,
        ];

        for (sample_type, native_bytes) in [
            (RasterSampleType::Float32, true),
            (RasterSampleType::Signed16, true),
            (RasterSampleType::Float64, false),
        ] {
            let mut metadata = base_meta.clone();
            metadata.sample_type = sample_type;
            let mut source = recording_raster(metadata);
            source.native_bytes = native_bytes;

            // Reference outputs from existing per-tile sampling.
            let expected = plans
                .iter()
                .map(|plan| plan.sample_heights(&source, ResamplingMethod::Average))
                .collect::<Result<Vec<_>, _>>()?;

            // Force every tile into Shared via tiny budget (1 sample = 8 bytes).
            let mut shared = Vec::new();
            for (key, plan) in plans.iter().enumerate() {
                match plan_average_tile_with_budget(*plan, &source, key, 8)? {
                    PlannedAverageTile::Shared(tile) => shared.push(tile),
                    PlannedAverageTile::Empty => {}
                    PlannedAverageTile::Pooled => {
                        panic!("expected large tile to be routed to shared scan")
                    }
                }
            }
            assert!(!shared.is_empty());

            for (workers, strip_target, strip_max, max_state) in [
                (1, 1024 * 1024, 2 * 1024 * 1024, usize::MAX), // single strip, 1 thread
                (4, 16 * 1024, 32 * 1024, usize::MAX),         // multi-strip vertical, 4 threads
                (4, 64, 64, usize::MAX),                       // horizontal single-row split
                (4, 8 * 1024, 16 * 1024, 1024),                // multi-batch state split
            ] {
                source.requests.lock().expect("requests lock").clear();
                let mut results = vec![Vec::new(); plans.len()];
                let cloned = shared
                    .iter()
                    .map(|tile| SharedAverageTile {
                        key: tile.key,
                        sample_type: tile.sample_type,
                        no_data: tile.no_data,
                        level: tile.level.clone(),
                        heightmap_len: tile.heightmap_len,
                        y_min: tile.y_min,
                        y_max: tile.y_max,
                        x_min: tile.x_min,
                        x_max: tile.x_max,
                        pixels: tile
                            .pixels
                            .iter()
                            .map(|pixel| ActivePixel {
                                dst_index: pixel.dst_index,
                                abs_x_min: pixel.abs_x_min,
                                abs_x_max: pixel.abs_x_max,
                                abs_y_min: pixel.abs_y_min,
                                abs_y_max: pixel.abs_y_max,
                                first_weight_y: pixel.first_weight_y,
                                last_weight_y: pixel.last_weight_y,
                                first_x_factor: pixel.first_x_factor,
                                last_x_factor: pixel.last_x_factor,
                                value: 0.0,
                                total_weight: 0.0,
                            })
                            .collect(),
                    })
                    .collect::<Vec<_>>();
                execute_shared_average_scan(
                    &source,
                    cloned,
                    SharedScanOptions {
                        worker_count: workers,
                        strip_target_bytes: strip_target,
                        strip_max_bytes: strip_max,
                        max_state_bytes: max_state,
                    },
                    |key, heights| {
                        results[key] = heights;
                        Ok(())
                    },
                )?;
                for (key, expected_heights) in expected.iter().enumerate() {
                    if results[key].is_empty() {
                        assert!(expected_heights.iter().all(|v| *v == 0.0));
                        continue;
                    }
                    assert_eq!(results[key].len(), expected_heights.len());
                    let actual_bits = results[key].iter().map(|v| v.to_bits()).collect::<Vec<_>>();
                    let expected_bits = expected_heights
                        .iter()
                        .map(|v| v.to_bits())
                        .collect::<Vec<_>>();
                    assert_eq!(
                        actual_bits, expected_bits,
                        "mismatch for {sample_type:?} workers={workers} target={strip_target} max={strip_max} state={max_state}"
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn shared_scan_reads_each_strip_once_across_multiple_zooms() -> Result<(), CtbError> {
        let metadata = RasterMetadata {
            width: 300,
            height: 260,
            band_count: 1,
            crs: Crs::Epsg4326,
            transform: AffineTransform::north_up(-10.0, 10.0, 20.0 / 300.0, -20.0 / 260.0)?,
            no_data: None,
            sample_type: RasterSampleType::Float32,
        };
        let source = recording_raster(metadata);
        let grid = GlobalGeodeticGrid::new(65)?;
        let mut shared = Vec::new();
        for (key, coord) in [
            TileCoord {
                zoom: 2,
                x: 3,
                y: 2,
            },
            TileCoord {
                zoom: 3,
                x: 7,
                y: 4,
            },
            TileCoord {
                zoom: 4,
                x: 15,
                y: 8,
            },
        ]
        .into_iter()
        .enumerate()
        {
            let plan = TerrainSamplePlan::new(grid, coord)?;
            if let PlannedAverageTile::Shared(tile) =
                plan_average_tile_with_budget(plan, &source, key, 8)?
            {
                shared.push(tile);
            }
        }
        assert_eq!(shared.len(), 3);
        let mut completed = 0_usize;
        execute_shared_average_scan(
            &source,
            shared,
            SharedScanOptions {
                worker_count: 2,
                strip_target_bytes: 16 * 1024 * 1024,
                strip_max_bytes: 32 * 1024 * 1024,
                max_state_bytes: 128 * 1024 * 1024,
            },
            |_key, _heights| {
                completed += 1;
                Ok(())
            },
        )?;
        assert_eq!(completed, 3);
        let requests = source.requests.lock().expect("requests lock").clone();
        // All 3 tiles across zoom 2, 3, and 4 share a single pass (1 strip read).
        assert_eq!(requests.len(), 1);
        Ok(())
    }

    #[test]
    fn shared_scan_propagates_read_errors_and_short_buffers() -> Result<(), CtbError> {
        let metadata = RasterMetadata {
            width: 300,
            height: 260,
            band_count: 1,
            crs: Crs::Epsg4326,
            transform: AffineTransform::north_up(-10.0, 10.0, 20.0 / 300.0, -20.0 / 260.0)?,
            no_data: None,
            sample_type: RasterSampleType::Float32,
        };
        let mut source = recording_raster(metadata);
        source.fail_after = Some(0);
        let grid = GlobalGeodeticGrid::new(65)?;
        let plan = TerrainSamplePlan::new(
            grid,
            TileCoord {
                zoom: 3,
                x: 7,
                y: 4,
            },
        )?;
        let PlannedAverageTile::Shared(tile) = plan_average_tile_with_budget(plan, &source, 0, 8)?
        else {
            panic!("expected shared tile");
        };
        let err = execute_shared_average_scan(
            &source,
            vec![tile],
            SharedScanOptions::with_workers(2),
            |_, _| Ok(()),
        )
        .expect_err("read error must propagate");
        assert!(matches!(err, CtbError::RasterRead(_)));

        let mut short_source = recording_raster(source.raster.metadata.clone());
        short_source.truncate = true;
        let PlannedAverageTile::Shared(tile) =
            plan_average_tile_with_budget(plan, &short_source, 0, 8)?
        else {
            panic!("expected shared tile");
        };
        let err = execute_shared_average_scan(
            &short_source,
            vec![tile],
            SharedScanOptions::with_workers(2),
            |_, _| Ok(()),
        )
        .expect_err("short buffer must fail");
        assert!(matches!(err, CtbError::RasterRead(_)));
        Ok(())
    }
}

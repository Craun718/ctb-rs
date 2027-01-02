use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

use ctb_rs::terrain::{ChildMask, HEIGHTMAP_SAMPLE_COUNT, HeightmapTerrain, WaterMask};
use geotiff_reader::GeoTiffFile;
use geotiff_writer::GeoTiffBuilder;
use ndarray::Array2;

#[derive(Clone, Copy)]
enum TestRasterDataType {
    Unsigned8,
    Float32,
    Float64,
}

struct TestGeoTransform {
    origin_x: f64,
    origin_y: f64,
    pixel_width: f64,
    pixel_height: f64,
}

impl TestGeoTransform {
    fn north_up(origin_x: f64, origin_y: f64, pixel_width: f64, pixel_height: f64) -> Self {
        Self {
            origin_x,
            origin_y,
            pixel_width,
            pixel_height,
        }
    }
}

fn temporary_directory(label: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let directory = std::env::temp_dir().join(format!("ctb-rs-cli-{label}-{nanos}"));
    fs::create_dir_all(&directory)?;
    Ok(directory)
}

fn write_geotiff_bytes(
    path: &Path,
    (width, height): (u32, u32),
    data_type: TestRasterDataType,
    samples: &[f64],
    epsg: u32,
    transform: TestGeoTransform,
    no_data: Option<f64>,
) -> Result<(), Box<dyn std::error::Error>> {
    let expected = usize::try_from(width)?.checked_mul(usize::try_from(height)?);
    if expected != Some(samples.len()) {
        return Err(format!("fixture requires {width}x{height} samples").into());
    }
    let builder = GeoTiffBuilder::new(width, height)
        .epsg(u16::try_from(epsg)?)
        .pixel_scale(transform.pixel_width, transform.pixel_height.abs())
        .origin(transform.origin_x, transform.origin_y);
    let builder = match no_data {
        Some(value) => builder.nodata(&value.to_string()),
        None => builder,
    };
    match data_type {
        TestRasterDataType::Unsigned8 => {
            let values = samples
                .iter()
                .map(|sample| *sample as u8)
                .collect::<Vec<_>>();
            let values = Array2::from_shape_vec((height as usize, width as usize), values)?;
            builder.write_2d(path, values.view())?;
        }
        TestRasterDataType::Float64 => {
            let values = samples.to_vec();
            let values = Array2::from_shape_vec((height as usize, width as usize), values)?;
            builder.write_2d(path, values.view())?;
        }
        TestRasterDataType::Float32 => {
            let values = samples
                .iter()
                .map(|sample| *sample as f32)
                .collect::<Vec<_>>();
            let values = Array2::from_shape_vec((height as usize, width as usize), values)?;
            builder.write_2d(path, values.view())?;
        }
    }
    Ok(())
}

fn write_float64_geotiff(
    path: &Path,
    width: u32,
    height: u32,
    samples: &[f64],
    epsg: u32,
    transform: TestGeoTransform,
) -> Result<(), Box<dyn std::error::Error>> {
    write_geotiff_bytes(
        path,
        (width, height),
        TestRasterDataType::Float64,
        samples,
        epsg,
        transform,
        None,
    )
}

fn write_float32_nodata_geotiff(
    path: &Path,
    samples: &[f64],
    no_data: f64,
) -> Result<(), Box<dyn std::error::Error>> {
    write_geotiff_bytes(
        path,
        (65, 65),
        TestRasterDataType::Float32,
        samples,
        4326,
        TestGeoTransform::north_up(-180.0, 90.0, 360.0 / 65.0, -180.0 / 65.0),
        Some(no_data),
    )
}

fn write_world_geotiff(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let samples = vec![100.0_f64; 65 * 65];
    write_float64_geotiff(
        path,
        65,
        65,
        &samples,
        4326,
        TestGeoTransform::north_up(-180.0, 90.0, 360.0 / 65.0, -180.0 / 65.0),
    )
}

fn write_small_geotiff(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    write_float64_geotiff(
        path,
        2,
        2,
        &[100.0_f64, 200.0, 300.0, 400.0],
        4326,
        TestGeoTransform::north_up(-1.0, 1.0, 1.0, -1.0),
    )
}

fn write_u8_geotiff(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    write_geotiff_bytes(
        path,
        (2, 2),
        TestRasterDataType::Unsigned8,
        &[10.0, 20.0, 30.0, 40.0],
        4326,
        TestGeoTransform::north_up(-1.0, 1.0, 1.0, -1.0),
        None,
    )
}

fn write_mercator_world_geotiff(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let origin_shift = std::f64::consts::PI * 6_378_137.0;
    let samples = vec![7.0_f64; 16];
    write_float64_geotiff(
        path,
        4,
        4,
        &samples,
        3857,
        TestGeoTransform::north_up(
            -origin_shift,
            origin_shift,
            origin_shift / 2.0,
            -origin_shift / 2.0,
        ),
    )
}

fn write_utm_geotiff(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let samples = vec![9.0_f64; 32 * 32];
    write_float64_geotiff(
        path,
        32,
        32,
        &samples,
        32630,
        TestGeoTransform::north_up(400_000.0, 100_000.0, 8_000.0, -8_000.0),
    )
}

fn open_geotiff(path: &Path) -> Result<GeoTiffFile, Box<dyn std::error::Error>> {
    Ok(GeoTiffFile::open(path)?)
}

fn read_f64_window(
    file: &GeoTiffFile,
    width: u32,
    height: u32,
) -> Result<Vec<f64>, Box<dyn std::error::Error>> {
    let width = usize::try_from(width)?;
    let height = usize::try_from(height)?;
    let samples = file.read_band_window::<f64>(0, 0, 0, height, width)?;
    Ok(samples.iter().copied().collect())
}

#[test]
fn terrain_cli_controls_layer_json() -> Result<(), Box<dyn std::error::Error>> {
    let directory = temporary_directory("layer-json")?;
    let input = directory.join("dem.tif");
    write_float32_nodata_geotiff(&input, &vec![-9999.0; 65 * 65], -9999.0)?;
    for (name, disabled) in [("default", false), ("disabled", true)] {
        let output = directory.join(name);
        fs::create_dir(&output)?;
        let mut command = Command::new(env!("CARGO_BIN_EXE_ctb-tile"));
        command.arg(&input).arg("--output-dir").arg(&output);
        if disabled {
            command.arg("--no-layerjson");
        }
        let result = command.output()?;
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(output.join("0/0/0.terrain").exists());
        assert_eq!(output.join("layer.json").exists(), !disabled);
        if !disabled {
            let layer: serde_json::Value =
                serde_json::from_slice(&fs::read(output.join("layer.json"))?)?;
            assert_eq!(layer["format"], "heightmap-1.0");
            assert_eq!(layer["projection"], "EPSG:4326");
        }
    }
    fs::remove_dir_all(directory)?;
    Ok(())
}

#[test]
fn ctb_tile_accepts_nodata_float32_geotiff() -> Result<(), Box<dyn std::error::Error>> {
    let directory = temporary_directory("tile-nodata")?;
    let input = directory.join("nodata-dem.tif");
    let output = directory.join("tiles");
    write_float32_nodata_geotiff(&input, &vec![-9999.0; 65 * 65], -9999.0)?;
    fs::create_dir(&output)?;

    let result = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .arg(&input)
        .args([
            "--output-dir",
            output.to_str().ok_or("invalid output path")?,
        ])
        .output()?;
    assert!(
        result.status.success(),
        "ctb-tile failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );

    let terrain = HeightmapTerrain::read_gzip(output.join("0/0/0.terrain"))?;
    assert_eq!(terrain.water_mask, WaterMask::AllLand);
    assert_eq!(terrain.heights, vec![5000; HEIGHTMAP_SAMPLE_COUNT]);
    fs::remove_dir_all(directory)?;
    Ok(())
}

#[test]
fn ctb_tile_writes_root_terrain_from_epsg_4545() -> Result<(), Box<dyn std::error::Error>> {
    let directory = temporary_directory("tile-epsg-4545")?;
    let input = directory.join("dem.tif");
    write_float64_geotiff(
        &input,
        16,
        16,
        &[123.0; 16 * 16],
        4545,
        TestGeoTransform::north_up(498_000.0, 2_652_000.0, 250.0, -250.0),
    )?;

    for (profile, max_zoom, root) in [
        ("geodetic", "11", "0/1/0.terrain"),
        ("mercator", "0", "0/0/0.terrain"),
    ] {
        let output = directory.join(profile);
        fs::create_dir(&output)?;
        let result = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
            .args(["--profile", profile, "-s", max_zoom, "-e", "0", "-c", "1"])
            .arg("--output-dir")
            .arg(&output)
            .arg(&input)
            .output()?;
        assert!(
            result.status.success(),
            "{profile} terrain failed: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        let terrain = HeightmapTerrain::read_gzip(output.join(root))?;
        assert_eq!(terrain.heights.len(), HEIGHTMAP_SAMPLE_COUNT);
        assert_eq!(terrain.heights[0], 5000);
    }

    let detail = HeightmapTerrain::read_gzip(directory.join("geodetic/11/3276/1296.terrain"))?;
    assert!(detail.heights.contains(&5615));
    fs::remove_dir_all(directory)?;
    Ok(())
}

#[test]
fn ctb_rs_prints_the_tool_overview_without_forwarding_arguments()
-> Result<(), Box<dyn std::error::Error>> {
    let binary = env!("CARGO_BIN_EXE_ctb-rs");
    let overview = Command::new(binary).output()?;
    assert!(overview.status.success());
    assert!(overview.stderr.is_empty());
    let stdout = String::from_utf8(overview.stdout)?;
    assert!(stdout.starts_with(concat!("ctb-rs ", env!("CARGO_PKG_VERSION"), "\n")));
    assert!(stdout.contains("Available tools:"));
    assert!(stdout.contains("Examples:"));
    for tool in ["ctb-tile", "ctb-info", "ctb-export", "ctb-extents"] {
        assert_eq!(stdout.matches(tool).count(), 2);
    }
    assert!(stdout.contains("Run <tool> --help"));
    for flag in ["-h", "--help"] {
        let help = Command::new(binary).arg(flag).output()?;
        assert!(help.status.success());
        assert!(help.stderr.is_empty());
        assert_eq!(help.stdout, stdout.as_bytes());
    }
    for args in [
        &["--unknown"][..],
        &["ctb-tile", "--help"],
        &["-V", "extra"],
    ] {
        let output = Command::new(binary).args(args).output()?;
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(!output.stderr.is_empty());
    }
    Ok(())
}

#[test]
fn ctb_cli_versions_match_cargo_package_version() -> Result<(), Box<dyn std::error::Error>> {
    let binaries = [
        ("ctb-rs", env!("CARGO_BIN_EXE_ctb-rs")),
        ("ctb-tile", env!("CARGO_BIN_EXE_ctb-tile")),
        ("ctb-info", env!("CARGO_BIN_EXE_ctb-info")),
        ("ctb-export", env!("CARGO_BIN_EXE_ctb-export")),
        ("ctb-extents", env!("CARGO_BIN_EXE_ctb-extents")),
    ];

    for (name, binary) in binaries {
        for flag in ["--version", "-V"] {
            let output = Command::new(binary).arg(flag).output()?;
            assert!(
                output.status.success(),
                "{name} {flag} failed: {:?}",
                output.stderr
            );
            assert_eq!(
                String::from_utf8(output.stdout)?.trim(),
                env!("CARGO_PKG_VERSION"),
                "{name} {flag}"
            );
        }
    }

    Ok(())
}

#[test]
fn ctb_tile_and_info_work_as_processes() -> Result<(), Box<dyn std::error::Error>> {
    let directory = temporary_directory("tile-info")?;
    let input = directory.join("dem.tif");
    let output = directory.join("tiles");
    write_world_geotiff(&input)?;
    fs::create_dir(&output)?;

    let tile = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args([
            "--output-dir",
            output.to_str().ok_or("invalid output path")?,
        ])
        .arg(&input)
        .output()?;
    assert!(
        tile.status.success(),
        "ctb-tile failed: {}",
        String::from_utf8_lossy(&tile.stderr)
    );
    let terrain = output.join("0/0/0.terrain");
    assert!(terrain.exists());

    let info = Command::new(env!("CARGO_BIN_EXE_ctb-info"))
        .arg(&terrain)
        .output()?;
    assert!(info.status.success());
    let stdout = String::from_utf8(info.stdout)?;
    assert_eq!(stdout, " None\nTile type: all land\n");

    let heights_info = Command::new(env!("CARGO_BIN_EXE_ctb-info"))
        .args(["-e", "-c", "-t"])
        .arg(&terrain)
        .output()?;
    assert!(heights_info.status.success());
    let heights_stdout = String::from_utf8(heights_info.stdout)?;
    assert!(heights_stdout.starts_with("Heights:\n5500 5500 5500 "));
    assert!(heights_stdout.ends_with('\n'));
    assert_eq!(heights_stdout.lines().count(), 66);

    let invalid_info = Command::new(env!("CARGO_BIN_EXE_ctb-info"))
        .arg(directory.join("missing.terrain"))
        .output()?;
    assert!(!invalid_info.status.success());
    assert!(String::from_utf8(invalid_info.stderr)?.starts_with("Error: "));
    fs::remove_dir_all(directory)?;
    Ok(())
}

#[test]
fn ctb_extents_and_export_work_as_processes() -> Result<(), Box<dyn std::error::Error>> {
    let directory = temporary_directory("extents-export")?;
    let input = directory.join("dem.tif");
    let extents = directory.join("extents");
    write_world_geotiff(&input)?;
    fs::create_dir(&extents)?;

    let extents_output = Command::new(env!("CARGO_BIN_EXE_ctb-extents"))
        .args([
            "--output-dir",
            extents.to_str().ok_or("invalid extents path")?,
        ])
        .arg(&input)
        .output()?;
    assert!(extents_output.status.success());
    assert!(
        extents.join("0.geojson").exists(),
        "generated files: {:?}",
        fs::read_dir(&extents)?.collect::<Result<Vec<_>, _>>()?
    );
    assert!(String::from_utf8(extents_output.stdout)?.contains("creating "));

    let terrain_path = directory.join("tile.terrain");
    HeightmapTerrain::new(
        vec![5000; HEIGHTMAP_SAMPLE_COUNT],
        ChildMask::empty(),
        WaterMask::AllLand,
    )?
    .write_gzip(&terrain_path)?;
    let exported = directory.join("tile.tif");
    let export_output = Command::new(env!("CARGO_BIN_EXE_ctb-export"))
        .args([
            "-i",
            terrain_path.to_str().ok_or("invalid terrain path")?,
            "-z",
            "0",
            "-x",
            "0",
            "-y",
            "0",
            "-o",
            exported.to_str().ok_or("invalid export path")?,
        ])
        .output()?;
    assert!(export_output.status.success());
    assert!(exported.exists());
    assert_eq!(
        String::from_utf8(export_output.stdout)?,
        format!(
            "Creating {} using zoom 0 from tile 0,0\n",
            exported.display()
        )
    );

    let fallback_export = directory.join("fallback.tif");
    let missing_export = Command::new(env!("CARGO_BIN_EXE_ctb-export"))
        .args(["-i"])
        .arg(directory.join("missing.terrain"))
        .args(["-z", "0", "-x", "0", "-y", "0", "-o"])
        .arg(&fallback_export)
        .output()?;
    assert!(missing_export.status.success());
    assert!(String::from_utf8(missing_export.stderr)?.starts_with("Error: "));
    assert_eq!(
        String::from_utf8(missing_export.stdout)?,
        format!(
            "Creating {} using zoom 0 from tile 0,0\n",
            fallback_export.display()
        )
    );
    let fallback = open_geotiff(&fallback_export)?;
    let fallback_samples = fallback.read_band_window::<i16>(0, 0, 0, 1, 1)?;
    assert_eq!(fallback_samples.iter().copied().collect::<Vec<_>>(), [0]);
    fs::remove_dir_all(directory)?;
    Ok(())
}

#[test]
fn ctb_extents_honours_geodetic_zoom_options() -> Result<(), Box<dyn std::error::Error>> {
    let directory = temporary_directory("extents-options")?;
    let input = directory.join("dem.tif");
    let extents = directory.join("extents");
    write_small_geotiff(&input)?;
    fs::create_dir(&extents)?;

    let output = Command::new(env!("CARGO_BIN_EXE_ctb-extents"))
        .args(["-p", "geodetic", "-t", "65", "-s", "1", "-e", "1", "-o"])
        .arg(&extents)
        .arg(&input)
        .output()?;
    assert!(output.status.success(), "{:?}", output.stderr);
    assert!(extents.join("1.geojson").exists());
    assert!(!extents.join("0.geojson").exists());

    let mercator = Command::new(env!("CARGO_BIN_EXE_ctb-extents"))
        .args(["-p", "mercator", "-o"])
        .arg(&extents)
        .arg(&input)
        .output()?;
    assert!(mercator.status.success(), "{:?}", mercator.stderr);
    assert!(
        extents.join("0.geojson").exists(),
        "generated files: {:?}",
        fs::read_dir(&extents)?.collect::<Result<Vec<_>, _>>()?
    );

    let missing_directory = Command::new(env!("CARGO_BIN_EXE_ctb-extents"))
        .args(["-o"])
        .arg(directory.join("missing"))
        .arg(&input)
        .output()?;
    assert!(missing_directory.status.success());
    assert!(String::from_utf8(missing_directory.stderr)?.contains("File could not be opened:"));

    fs::remove_dir_all(directory)?;
    Ok(())
}

#[test]
fn ctb_tile_excludes_vrt_nodata_from_terrain_averages() -> Result<(), Box<dyn std::error::Error>> {
    let directory = temporary_directory("vrt-nodata")?;
    write_float64_geotiff(
        &directory.join("dem.tif"),
        2,
        1,
        &[120.0, -9999.0],
        4326,
        TestGeoTransform::north_up(100.0, 25.0, 0.05, -0.05),
    )?;
    let vrt = directory.join("dem.vrt");
    fs::write(
        &vrt,
        r#"<VRTDataset rasterXSize="2" rasterYSize="1">
  <SRS>EPSG:4326</SRS>
  <GeoTransform>100, 0.05, 0, 25, 0, -0.05</GeoTransform>
  <VRTRasterBand dataType="Int16" band="1">
    <NoDataValue>-9999</NoDataValue>
    <ComplexSource>
      <SourceFilename relativeToVRT="1">dem.tif</SourceFilename>
      <SourceBand>1</SourceBand>
      <SrcRect xOff="0" yOff="0" xSize="2" ySize="1" />
      <DstRect xOff="0" yOff="0" xSize="2" ySize="1" />
      <NODATA>-9999</NODATA>
    </ComplexSource>
  </VRTRasterBand>
</VRTDataset>"#,
    )?;
    let result = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args(["-s", "5", "-e", "5", "-o"])
        .arg(&directory)
        .arg(&vrt)
        .output()?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let tile = HeightmapTerrain::read_gzip(directory.join("5/49/20.terrain"))?;
    // This pixel straddles the valid 120 m sample and the masked sample.
    // Quantized height: (120 + 1000) * 5 = 5600.
    assert_eq!(tile.heights[36 * 65 + 51], 5600);
    fs::remove_dir_all(directory)?;
    Ok(())
}

#[test]
fn ctb_tile_and_extents_accept_vrt_input() -> Result<(), Box<dyn std::error::Error>> {
    let directory = temporary_directory("vrt-input")?;
    let source = directory.join("dem.tif");
    let vrt = directory.join("dem.vrt");
    write_small_geotiff(&source)?;
    let vrt_xml = r#"<VRTDataset rasterXSize="2" rasterYSize="2">
  <SRS>EPSG:4326</SRS>
  <GeoTransform>-1, 1, 0, 1, 0, -1</GeoTransform>
  <VRTRasterBand dataType="Float64" band="1">
    <SimpleSource>
      <SourceFilename relativeToVRT="1">dem.tif</SourceFilename>
      <SourceBand>1</SourceBand>
      <SrcRect xOff="0" yOff="0" xSize="2" ySize="2" />
      <DstRect xOff="0" yOff="0" xSize="2" ySize="2" />
    </SimpleSource>
  </VRTRasterBand>
</VRTDataset>
"#;
    fs::write(&vrt, vrt_xml)?;

    let terrain = directory.join("terrain");
    fs::create_dir(&terrain)?;
    let tile = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args(["-s", "0", "-e", "0", "-o"])
        .arg(&terrain)
        .arg(&vrt)
        .output()?;
    assert!(tile.status.success(), "{:?}", tile.stderr);
    assert!(terrain.join("0/0/0.terrain").exists());

    let extents = directory.join("extents");
    fs::create_dir(&extents)?;
    let extents_output = Command::new(env!("CARGO_BIN_EXE_ctb-extents"))
        .args(["-s", "0", "-e", "0", "-o"])
        .arg(&extents)
        .arg(&vrt)
        .output()?;
    assert!(
        extents_output.status.success(),
        "{:?}",
        extents_output.stderr
    );
    assert!(extents.join("0.geojson").exists());

    fs::remove_dir_all(directory)?;
    Ok(())
}

#[test]
fn ctb_tile_rejects_non_geotiff_raster_formats() -> Result<(), Box<dyn std::error::Error>> {
    let directory = temporary_directory("unsupported-raster")?;
    for extension in ["nc", "h5", "jp2"] {
        let input = directory.join(format!("dem.{extension}"));
        let output = directory.join(format!("output-{extension}"));
        fs::write(&input, [0_u8])?;
        fs::create_dir(&output)?;

        let result = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
            .args(["-s", "0", "-e", "0", "-o"])
            .arg(&output)
            .arg(&input)
            .output()?;
        assert!(
            !result.status.success(),
            "{extension} input must be rejected before tiles are written"
        );
        assert!(
            String::from_utf8(result.stderr)?.contains("is not supported"),
            "{extension} should be rejected by the input format guard"
        );
        assert!(!output.join("0/0/0.terrain").exists());
        assert!(!output.join("0/0/0.tif").exists());
    }
    fs::remove_dir_all(directory)?;
    Ok(())
}

#[test]
fn ctb_tile_honours_zoom_range_and_supported_resampling() -> Result<(), Box<dyn std::error::Error>>
{
    let directory = temporary_directory("tile-options")?;
    let input = directory.join("dem.tif");
    write_small_geotiff(&input)?;

    for method in [
        "nearest",
        "bilinear",
        "cubic",
        "cubicspline",
        "lanczos",
        "average",
        "mode",
        "max",
        "min",
        "med",
        "q1",
        "q3",
    ] {
        let output = directory.join(method);
        fs::create_dir(&output)?;
        let result = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
            .args(["-s", "1", "-e", "1", "-r", method, "-t", "65"])
            .arg("--output-dir")
            .arg(&output)
            .arg(&input)
            .output()?;
        assert!(result.status.success(), "{method}: {:?}", result.stderr);
        assert!(output.join("1/1/0.terrain").exists());
        assert!(!output.join("0").exists());
        assert!(!output.join("2").exists());
    }

    let terrain_option_output = directory.join("terrain-option");
    fs::create_dir(&terrain_option_output)?;
    let terrain_option = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args(["-n", "COMPRESS=DEFLATE", "-o"])
        .arg(&terrain_option_output)
        .arg(&input)
        .output()?;
    assert!(!terrain_option.status.success());
    assert!(!terrain_option_output.join("0").exists());

    let mercator_output = directory.join("terrain-mercator");
    fs::create_dir(&mercator_output)?;
    let unsupported_profile = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args(["--profile", "mercator", "-s", "0", "-e", "0", "-o"])
        .arg(&mercator_output)
        .arg(&input)
        .output()?;
    assert!(
        unsupported_profile.status.success(),
        "{:?}",
        unsupported_profile.stderr
    );
    assert!(mercator_output.join("0/0/0.terrain").exists());

    fs::remove_dir_all(directory)?;
    Ok(())
}

#[test]
fn ctb_tile_requires_a_full_terrain_heightmap() -> Result<(), Box<dyn std::error::Error>> {
    let directory = temporary_directory("terrain-size")?;
    let input = directory.join("dem.tif");
    write_world_geotiff(&input)?;
    for size in ["64", "65", "256"] {
        let output = directory.join(size);
        fs::create_dir(&output)?;
        let result = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
            .args(["-t", size, "-s", "0", "-o"])
            .arg(&output)
            .arg(&input)
            .output()?;
        let stderr = String::from_utf8(result.stderr)?;
        if size == "64" {
            assert!(!result.status.success());
            assert!(
                stderr.contains("at least 65") && stderr.contains("64"),
                "{stderr}"
            );
            assert!(!stderr.contains("panicked"));
            assert_eq!(fs::read_dir(&output)?.count(), 0);
        } else {
            assert!(result.status.success(), "{stderr}");
            let tile = HeightmapTerrain::read_gzip(output.join("0/0/0.terrain"))?;
            assert_eq!(tile.heights.len(), HEIGHTMAP_SAMPLE_COUNT);
        }
    }
    fs::remove_dir_all(directory)?;
    Ok(())
}

#[test]
fn ctb_tile_writes_geotiff_rastertiler_tiles() -> Result<(), Box<dyn std::error::Error>> {
    let directory = temporary_directory("tile-gtiff")?;
    let input = directory.join("dem.tif");
    let output = directory.join("tiles");
    write_small_geotiff(&input)?;
    fs::create_dir(&output)?;

    let result = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args(["-f", "GTiff", "-t", "4", "-s", "0", "-e", "0", "-o"])
        .arg(&output)
        .arg(&input)
        .output()?;
    assert!(result.status.success(), "{:?}", result.stderr);
    let tile = output.join("0/0/0.tif");
    assert!(tile.exists());
    let file = open_geotiff(&tile)?;
    assert_eq!(file.width(), 4);
    assert_eq!(file.height(), 4);
    assert_eq!(file.epsg(), Some(4326));
    let transform = file.transform().ok_or("missing GeoTIFF transform")?;
    assert_eq!(transform.origin_x, -180.0);
    assert_eq!(transform.origin_y, 90.0);
    assert_eq!(transform.pixel_width, 45.0);
    assert_eq!(transform.pixel_height, -45.0);

    let deflate_output = directory.join("deflate");
    fs::create_dir(&deflate_output)?;
    let deflate_option = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args(["-f", "GTiff", "-n", "COMPRESS=DEFLATE", "-o"])
        .arg(&deflate_output)
        .arg(&input)
        .output()?;
    assert!(
        deflate_option.status.success(),
        "{:?}",
        deflate_option.stderr
    );
    let deflate_file = open_geotiff(&deflate_output.join("0/0/0.tif"))?;
    assert_eq!(deflate_file.width(), 65);

    let lzw_output = directory.join("lzw");
    fs::create_dir(&lzw_output)?;
    let lzw_option = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args(["-f", "GTiff", "-n", "COMPRESS=LZW", "-o"])
        .arg(&lzw_output)
        .arg(&input)
        .output()?;
    assert!(lzw_option.status.success(), "{:?}", lzw_option.stderr);
    let lzw_file = open_geotiff(&lzw_output.join("0/0/0.tif"))?;
    assert_eq!(lzw_file.width(), 65);

    let zstd_output = directory.join("zstd");
    fs::create_dir(&zstd_output)?;
    let zstd_option = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args(["-f", "GTiff", "-n", "COMPRESS=ZSTD", "-o"])
        .arg(&zstd_output)
        .arg(&input)
        .output()?;
    assert!(zstd_option.status.success(), "{:?}", zstd_option.stderr);
    let zstd_file = open_geotiff(&zstd_output.join("0/0/0.tif"))?;
    assert_eq!(zstd_file.width(), 65);
    assert_eq!(zstd_file.epsg(), Some(4326));

    let byte_input = directory.join("byte-dem.tif");
    write_u8_geotiff(&byte_input)?;
    let jpeg_output = directory.join("jpeg");
    fs::create_dir(&jpeg_output)?;
    let jpeg_option = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args(["-f", "GTiff", "-n", "COMPRESS=JPEG", "-o"])
        .arg(&jpeg_output)
        .arg(&byte_input)
        .output()?;
    assert!(jpeg_option.status.success(), "{:?}", jpeg_option.stderr);
    assert!(jpeg_output.join("0/0/0.tif").exists());

    let lerc_output = directory.join("lerc");
    fs::create_dir(&lerc_output)?;
    let lerc_option = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args(["-f", "GTiff", "-n", "COMPRESS=LERC", "-o"])
        .arg(&lerc_output)
        .arg(&input)
        .output()?;
    assert!(lerc_option.status.success(), "{:?}", lerc_option.stderr);
    assert!(lerc_output.join("0/0/0.tif").exists());

    let invalid_jpeg_output = directory.join("invalid-jpeg");
    fs::create_dir(&invalid_jpeg_output)?;
    let invalid_jpeg = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args(["-f", "GTiff", "-n", "COMPRESS=JPEG", "-o"])
        .arg(&invalid_jpeg_output)
        .arg(&input)
        .output()?;
    assert!(!invalid_jpeg.status.success());
    assert!(!invalid_jpeg_output.join("0/0/0.tif").exists());

    let bigtiff_output = directory.join("bigtiff");
    fs::create_dir(&bigtiff_output)?;
    let bigtiff_option = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args(["-f", "GTiff", "-n", "BIGTIFF=YES", "-o"])
        .arg(&bigtiff_output)
        .arg(&input)
        .output()?;
    assert!(
        bigtiff_option.status.success(),
        "{:?}",
        bigtiff_option.stderr
    );
    assert_eq!(
        fs::read(bigtiff_output.join("0/0/0.tif"))?.get(..4),
        Some([b'I', b'I', 43, 0].as_slice())
    );

    for (label, bigtiff_value, expected_header) in [
        ("classic", "NO", &[b'I', b'I', 42, 0][..]),
        ("auto", "IF_NEEDED", &[b'I', b'I', 42, 0][..]),
    ] {
        let output = directory.join(format!("bigtiff-{label}"));
        fs::create_dir(&output)?;
        let option = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
            .args([
                "-f",
                "GTiff",
                "-n",
                &format!("BIGTIFF={bigtiff_value}"),
                "-o",
            ])
            .arg(&output)
            .arg(&input)
            .output()?;
        assert!(
            option.status.success(),
            "BIGTIFF={bigtiff_value}: {:?}",
            option.stderr
        );
        assert_eq!(
            fs::read(output.join("0/0/0.tif"))?.get(..4),
            Some(expected_header),
            "BIGTIFF={bigtiff_value} header"
        );
    }

    let predictor_output = directory.join("predictor");
    fs::create_dir(&predictor_output)?;
    let predictor_option = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args([
            "-f",
            "GTiff",
            "-n",
            "COMPRESS=DEFLATE",
            "-n",
            "PREDICTOR=3",
            "-o",
        ])
        .arg(&predictor_output)
        .arg(&input)
        .output()?;
    assert!(
        predictor_option.status.success(),
        "{:?}",
        predictor_option.stderr
    );
    let predictor_file = open_geotiff(&predictor_output.join("0/0/0.tif"))?;
    assert_eq!(predictor_file.width(), 65);

    let tiled_output = directory.join("tiled");
    fs::create_dir(&tiled_output)?;
    let tiled_option = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args([
            "-f",
            "GTiff",
            "-n",
            "TILED=YES",
            "-n",
            "BLOCKXSIZE=32",
            "-n",
            "BLOCKYSIZE=16",
            "-o",
        ])
        .arg(&tiled_output)
        .arg(&input)
        .output()?;
    assert!(tiled_option.status.success(), "{:?}", tiled_option.stderr);
    assert!(tiled_output.join("0/0/0.tif").exists());

    let invalid_predictor_output = directory.join("invalid-predictor");
    fs::create_dir(&invalid_predictor_output)?;
    let invalid_predictor = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args([
            "-f",
            "GTiff",
            "-n",
            "COMPRESS=DEFLATE",
            "-n",
            "PREDICTOR=2",
            "-o",
        ])
        .arg(&invalid_predictor_output)
        .arg(&input)
        .output()?;
    assert!(!invalid_predictor.status.success());
    assert!(!invalid_predictor_output.join("0/0/0.tif").exists());

    let integer_predictor_2_output = directory.join("integer-predictor-2");
    fs::create_dir(&integer_predictor_2_output)?;
    let integer_predictor_2 = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args([
            "-f",
            "GTiff",
            "-n",
            "COMPRESS=DEFLATE",
            "-n",
            "PREDICTOR=2",
            "-t",
            "4",
            "-s",
            "0",
            "-e",
            "0",
            "-o",
        ])
        .arg(&integer_predictor_2_output)
        .arg(&byte_input)
        .output()?;
    assert!(
        integer_predictor_2.status.success(),
        "{:?}",
        integer_predictor_2.stderr
    );
    let integer_predictor_2_file = open_geotiff(&integer_predictor_2_output.join("0/0/0.tif"))?;
    assert_eq!(integer_predictor_2_file.width(), 4);

    let integer_predictor_3_output = directory.join("integer-predictor-3");
    fs::create_dir(&integer_predictor_3_output)?;
    let integer_predictor_3 = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args([
            "-f",
            "GTiff",
            "-n",
            "COMPRESS=DEFLATE",
            "-n",
            "PREDICTOR=3",
            "-o",
        ])
        .arg(&integer_predictor_3_output)
        .arg(&byte_input)
        .output()?;
    assert!(!integer_predictor_3.status.success());
    assert!(!integer_predictor_3_output.join("0/0/0.tif").exists());

    let predictor_4_output = directory.join("predictor-4");
    fs::create_dir(&predictor_4_output)?;
    let predictor_4 = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args([
            "-f",
            "GTiff",
            "-n",
            "COMPRESS=DEFLATE",
            "-n",
            "PREDICTOR=4",
            "-o",
        ])
        .arg(&predictor_4_output)
        .arg(&input)
        .output()?;
    assert!(!predictor_4.status.success());
    assert!(!predictor_4_output.join("0/0/0.tif").exists());

    let incompatible_profile_output = directory.join("incompatible-mercator");
    fs::create_dir(&incompatible_profile_output)?;
    let incompatible_profile = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args([
            "-f", "GTiff", "-p", "mercator", "-t", "4", "-s", "0", "-e", "0", "-o",
        ])
        .arg(&incompatible_profile_output)
        .arg(&input)
        .output()?;
    assert!(
        incompatible_profile.status.success(),
        "4326 to 3857 reprojection failed: {:?}",
        incompatible_profile.stderr
    );
    let reprojected = open_geotiff(&incompatible_profile_output.join("0/0/0.tif"))?;
    assert_eq!(reprojected.epsg(), Some(3857));

    fs::remove_dir_all(directory)?;
    Ok(())
}

#[test]
fn ctb_tile_writes_mercator_direct_source_gtiff() -> Result<(), Box<dyn std::error::Error>> {
    let directory = temporary_directory("tile-gtiff-mercator")?;
    let input = directory.join("dem-3857.tif");
    let output = directory.join("tiles");
    write_mercator_world_geotiff(&input)?;
    fs::create_dir(&output)?;

    let result = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args([
            "-f", "GTiff", "-p", "mercator", "-t", "4", "-s", "0", "-e", "0", "-o",
        ])
        .arg(&output)
        .arg(&input)
        .output()?;
    assert!(result.status.success(), "{:?}", result.stderr);
    let file = open_geotiff(&output.join("0/0/0.tif"))?;
    assert_eq!(file.epsg(), Some(3857));
    let transform = file.transform().ok_or("missing GeoTIFF transform")?;
    let origin_shift = std::f64::consts::PI * 6_378_137.0;
    assert_eq!(transform.origin_x, -origin_shift);
    assert_eq!(transform.origin_y, origin_shift);
    assert_eq!(transform.pixel_width, origin_shift / 2.0);
    assert_eq!(transform.pixel_height, -origin_shift / 2.0);
    let values = read_f64_window(&file, 4, 4)?;
    assert!(values.iter().all(|value| *value == 7.0));

    fs::remove_dir_all(directory)?;
    Ok(())
}

#[test]
fn ctb_tile_reprojects_arbitrary_epsg_input() -> Result<(), Box<dyn std::error::Error>> {
    let directory = temporary_directory("tile-projected-epsg")?;
    let input = directory.join("dem-32630.tif");
    write_utm_geotiff(&input)?;

    let terrain_output = directory.join("terrain");
    fs::create_dir(&terrain_output)?;
    let terrain_result = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args(["-p", "geodetic", "-s", "6", "-e", "6", "-o"])
        .arg(&terrain_output)
        .arg(&input)
        .output()?;
    assert!(
        terrain_result.status.success(),
        "{:?}",
        terrain_result.stderr
    );
    assert!(terrain_output.join("6/62/32.terrain").exists());

    let mercator_output = directory.join("mercator");
    fs::create_dir(&mercator_output)?;
    let mercator_result = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args([
            "-f", "GTiff", "-p", "mercator", "-t", "4", "-s", "6", "-e", "6", "-o",
        ])
        .arg(&mercator_output)
        .arg(&input)
        .output()?;
    assert!(
        mercator_result.status.success(),
        "{:?}",
        mercator_result.stderr
    );
    let tile = open_geotiff(&mercator_output.join("6/31/32.tif"))?;
    assert_eq!(tile.epsg(), Some(3857));
    let values = read_f64_window(&tile, 4, 4)?;
    assert!(
        values.contains(&9.0),
        "reprojected Mercator tile did not sample the UTM fixture: {values:?}"
    );

    fs::remove_dir_all(directory)?;
    Ok(())
}

#[test]
fn ctb_tile_gtiff_nearest_uses_strict_source_bounds() -> Result<(), Box<dyn std::error::Error>> {
    let directory = temporary_directory("tile-gtiff-nearest")?;
    let input = directory.join("dem.tif");
    let output = directory.join("tiles");
    write_small_geotiff(&input)?;
    fs::create_dir(&output)?;
    let result = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args(["-f", "GTiff", "-r", "nearest", "-s", "0", "-e", "0", "-o"])
        .arg(&output)
        .arg(&input)
        .output()?;
    assert!(result.status.success(), "{:?}", result.stderr);
    let file = open_geotiff(&output.join("0/0/0.tif"))?;
    let samples = read_f64_window(&file, 65, 65)?;
    // The final z0 column is centred at -1.3846°, outside the [-1, 1]
    // source bounds. RasterTiler must retain its initial destination 0.
    assert_eq!(samples[32 * 65 + 64], 0.0);
    fs::remove_dir_all(directory)?;
    Ok(())
}

#[test]
fn ctb_tile_matches_worker_progress_and_resume_contracts() -> Result<(), Box<dyn std::error::Error>>
{
    let directory = temporary_directory("tile-workers")?;
    let input = directory.join("dem.tif");
    write_small_geotiff(&input)?;
    let sequential = directory.join("sequential");
    let parallel = directory.join("parallel");
    let quiet = directory.join("quiet");
    let verbose = directory.join("verbose");
    for output in [&sequential, &parallel, &quiet, &verbose] {
        fs::create_dir(output)?;
    }

    let one_worker = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args(["-c", "1", "-s", "1", "-e", "1", "-o"])
        .arg(&sequential)
        .arg(&input)
        .output()?;
    assert!(one_worker.status.success());
    assert!(one_worker.stdout.is_empty());

    let two_workers = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args(["-c", "2", "-s", "1", "-e", "1", "-o"])
        .arg(&parallel)
        .arg(&input)
        .output()?;
    assert!(two_workers.status.success());
    assert!(two_workers.stdout.is_empty());

    for x in 1..=2 {
        for y in 0..=1 {
            let tile = format!("1/{x}/{y}.terrain");
            let left = HeightmapTerrain::read_gzip(sequential.join(&tile))?;
            let right = HeightmapTerrain::read_gzip(parallel.join(&tile))?;
            assert_eq!(left, right);
        }
    }

    let quiet_output = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args(["-q", "-s", "1", "-e", "1", "-o"])
        .arg(&quiet)
        .arg(&input)
        .output()?;
    assert!(quiet_output.status.success());
    assert!(quiet_output.stdout.is_empty());

    let verbose_output = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args(["-v", "-c", "2", "-s", "1", "-e", "1", "-o"])
        .arg(&verbose)
        .arg(&input)
        .output()?;
    assert!(verbose_output.status.success());
    let verbose_stdout = String::from_utf8(verbose_output.stdout)?;
    assert!(verbose_stdout.contains("created "));
    assert!(verbose_stdout.contains(" in thread "));

    let sentinel = sequential.join("1/1/0.terrain");
    fs::write(&sentinel, b"preserve-existing-tile")?;
    let resumed = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args(["-R", "-s", "1", "-e", "1", "-o"])
        .arg(&sequential)
        .arg(&input)
        .output()?;
    assert!(resumed.status.success());
    assert_eq!(fs::read(&sentinel)?, b"preserve-existing-tile");

    let absent_directory = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args(["-o"])
        .arg(directory.join("absent"))
        .arg(&input)
        .output()?;
    assert!(!absent_directory.status.success());
    assert!(String::from_utf8(absent_directory.stderr)?.contains("does not exist"));

    fs::remove_dir_all(directory)?;
    Ok(())
}

#[test]
fn ctb_tile_prints_display_for_invalid_zoom_range() -> Result<(), Box<dyn std::error::Error>> {
    let directory = temporary_directory("tile-invalid-zoom")?;
    let input = directory.join("dem.tif");
    let output = directory.join("tiles");
    write_small_geotiff(&input)?;
    fs::create_dir(&output)?;

    let result = Command::new(env!("CARGO_BIN_EXE_ctb-tile"))
        .args([
            "--output-dir",
            output.to_str().ok_or("invalid output path")?,
            "--start-zoom",
            "8",
            "--end-zoom",
            "12",
        ])
        .arg(&input)
        .output()?;

    assert!(!result.status.success());
    let stderr = String::from_utf8(result.stderr)?;
    assert!(stderr.starts_with("Error: "), "{stderr}");
    assert!(stderr.contains("maximum ("), "{stderr}");
    assert!(stderr.contains(">= start (8)"), "{stderr}");
    assert!(stderr.contains(">= end (12)"), "{stderr}");
    assert!(!stderr.contains("InvalidZoomRange"), "{stderr}");

    fs::remove_dir_all(directory)?;
    Ok(())
}

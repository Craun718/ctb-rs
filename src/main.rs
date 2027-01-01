use std::{env, process::ExitCode};

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn print_overview() {
    println!(
        "ctb-rs {VERSION}
A pure Rust implementation of Cesium Terrain Builder.

Available tools:
  ctb-tile      Generate terrain or GeoTIFF tiles from a DEM
  ctb-info      Inspect a terrain tile
  ctb-export    Export a terrain tile to GeoTIFF
  ctb-extents   Generate tile coverage extents as GeoJSON

Examples:
  ctb-tile -o ./terrain dem.tif
  ctb-info ./terrain/0/0/0.terrain
  ctb-export -i tile.terrain -z 0 -x 0 -y 0 -o tile.tif
  ctb-extents -o ./extents dem.tif

Run <tool> --help for more information."
    );
}

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    match (args.next(), args.next()) {
        (None, None) => print_overview(),
        (Some(flag), None) if flag == "-h" || flag == "--help" => print_overview(),
        (Some(flag), None) if flag == "-V" || flag == "--version" => println!("{VERSION}"),
        _ => {
            eprintln!("Usage: ctb-rs [-h | --help | -V | --version]");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

# ctb-rs

[English](README.md) | **简体中文**

`ctb-rs` 是 [cesium-terrain-builder](https://github.com/ahuarte47/cesium-terrain-builder)
（C++ CTB 0.4.1）的纯 Rust 重写，用于为 [Cesium](http://cesiumjs.org) 的
`CesiumTerrainProvider` 生成 [heightmap-1.0](http://cesiumjs.org/data-and-assets/terrain/formats/heightmap-1.0.html)
地形切片。它逐模块对齐原版 `libctb` 及四个命令行工具 `ctb-tile`、`ctb-info`、`ctb-export`、
`ctb-extents` 的接口、输出和错误路径。

本工具只负责生成切片，不负责把切片发布给浏览器。发布可使用
[Cesium Terrain Server](https://github.com/geo-data/cesium-terrain-server)。

## 开发计划

- [x] 函数级一比一复刻原版实现
- [x] 在输出结果不变的前提下进行优化
- [ ] 性能达到cpp版同级水平
- [x] 提供输出 layer.json 的库接口
- [ ] 支持输出quantized-mesh

## 特性

库调用方可在地形瓦片写入完成后，使用 `tileset::write_layer_json` 根据网格和瓦片计划生成 Cesium 元数据。
`ctb-tile` 默认在地形输出中生成该文件，使用 `--no-layerjson` 可关闭。

- **纯 Rust，无 GDAL/PROJ FFI**：不链接 GDAL、PROJ 或任何 C/C++ GIS FFI；GeoTIFF/VRT
  输入读取使用 `geotiff-reader`，GeoTIFF 写出使用 `geotiff-writer`，标准 VRT XML
  由项目内兼容层解析；通用 EPSG 坐标变换使用纯 Rust proj4rs。
- **行为基准对齐**：瓦片生成以 C++ CTB 为行为基准。可选的 `layer.json` 输出是 ctb-rs 扩展。
- **TMS 双 profile**：Global Geodetic（EPSG:4326）与 Global Mercator（EPSG:3857），
  y 轴自南向北。Geodetic 根层为 `2x1`，Mercator 根层为 `1x1`。
- **12 种重采样算法**：nearest、bilinear、cubic、cubicspline、lanczos、average、mode、
  max、min、med、q1、q3。
- **`#![forbid(unsafe_code)]`**：库代码不含 unsafe。

## 命令行工具

本地构建和安装都包含 `ctb-rs`。直接运行、传入 `-h` 或 `--help` 可查看四个工具及其使用示例。
`-V` 或 `--version` 输出 Cargo 包版本，其余参数返回非零退出码。请直接调用各工具，例如 `ctb-tile --help`。

四个工具沿用原版名称，`--version` 输出 Rust 包版本。C++ 基准版本固定为 `0.4.1`。

### `ctb-tile`

从 GeoTIFF 或 VRT DEM 生成 `{z}/{x}/{y}.terrain` 切片，使用 `-f GTiff` 可输出 GeoTIFF。
默认最大 zoom 由源栅格在目标网格坐标系下的分辨率决定。运行前请先创建输出目录。

```sh
mkdir -p ./terrain-tiles
ctb-tile --output-dir ./terrain-tiles dem.tif
```

两种输出格式都根据所选的网格类型确定默认尺寸。

| 参数 | Geodetic（默认） | Mercator |
| --- | ---: | ---: |
| 默认网格边长（像素） | 65 | 256 |
| Terrain 高度图尺寸 | 65×65 | 65×65 |
| GTiff 默认输出尺寸 | 65×65 | 256×256 |

`-t` 设置网格边长。Terrain 要求边长至少为 65 像素，始终读取左上角的 65×65 个像素。
GTiff 按网格尺寸输出，最小边长为 2 像素。`-r` 和 `-n` 仅对 GTiff 生效。
Terrain 固定使用平均重采样，传入创建选项会报错。

```text
-o, --output-dir <dir>          输出目录（默认当前目录）
-f, --output-format <format>    Terrain（默认）或 GTiff
-p, --profile <profile>         geodetic（默认）或 mercator
-t, --tile-size <size>          网格边长（像素，默认值取决于网格类型）
-s, --start-zoom <zoom>         起始（最高）zoom，默认源推导最大值
-e, --end-zoom <zoom>           结束（最低）zoom，默认 0
-r, --resampling-method <name>  GTiff 重采样算法（默认 average）
-n, --creation-option <opt>     GTiff 创建选项，可多次指定 NAME=VALUE
-z, --error-threshold <px>      仅支持默认值 0.125
-m, --warp-memory <bytes>       仅支持默认值 0
-c, --thread-count <count>      工作线程数，非正值按 CPU 数
-R, --resume                    不覆盖已写出的最终切片
    --no-layerjson              不为地形输出生成 layer.json
-q, --quiet                     仅输出错误
-v, --verbose                   输出每个完成的切片
```

### `ctb-info`

打印一个 `.terrain` 文件的信息（child 可用性、水/陆分类、可选的 ASCII 高程矩阵）。

```sh
ctb-info --show-heights ./terrain-tiles/0/0/0.terrain
```

### `ctb-export`

把 `.terrain` 切片导出为 GeoTIFF。terrain 文件不含自身位置，需通过参数指定 zoom 与 TMS 坐标。

```sh
ctb-export -i ./terrain-tiles/0/0/0.terrain -z 0 -x 0 -y 0 -o tile.tif
```

### `ctb-extents`

把源 DEM 会覆盖到的切片范围按 zoom 输出为 GeoJSON 文件。

```sh
mkdir -p ./extents
ctb-extents --output-dir ./extents dem.tif
```

## 栅格格式

请使用单波段、正北朝上的 GeoTIFF（含 BigTIFF）或受支持的 VRT。
不支持旋转或倾斜的地理变换，也不支持 `.nc`、`.h5`、`.jp2` 等格式。

- VRT 需提供可识别的 EPSG 代码，例如 `<SRS>EPSG:4326</SRS>`。EPSG:4326 和 EPSG:3857 使用内建公式，其它受支持的 EPSG 代码通过 `proj4rs` 进行坐标转换。VRT 读取器不支持通用 WKT 解析。
- VRT 支持显式声明 `SrcRect` 和 `DstRect` 的部分 `SimpleSource` 与 `ComplexSource` 功能。暂不支持 Warped VRT 和像元函数。`ctb-tile` 无法对声明为 Float32 的 VRT 波段采样，Float32 数据请使用 GeoTIFF。
- VRT 合成时，未覆盖区域使用波段的 `NoDataValue` 填充，未声明时填零。`ComplexSource` 中被屏蔽的样本会保留原有像元值。

## 构建

本项目使用 Rust 2024 edition，需要较新的 Rust 工具链（1.88 及以上）。

```sh
cargo build --release
```

本地构建会在 `target/release/` 生成五个可执行文件。以下命令会安装全部五个文件。
CI 发布包仅包含四个独立工具 `ctb-tile`、`ctb-info`、`ctb-export` 和 `ctb-extents`。

```sh
cargo install --path .
```

## 测试

集成测试覆盖使用说明入口和四个工具的核心路径，并生成临时 GeoTIFF 和 VRT 作为输入。

```sh
cargo test
```

真实 Copernicus DEM fixture 由 Git LFS 管理，位于
`tests/Copernicus_DSM_COG_10_N22_00_E108_00_DEM.tif`；克隆后若 LFS 对象未
自动拉取，执行 `git lfs pull`。

`scripts/` 下提供与 C++ 基准程序对比的验证脚本：

- `verify-ctb-oracle.zsh`：对照 C++ CTB 输出做切片差分。
- `benchmark-ctb-tile.sh`：`ctb-tile` 性能基准。
- `benchmark-ctb-cpp-rust-timeout.zsh`：先跑 C++ 并记录墙钟，再以两倍
  C++ 墙钟作为 Rust timeout，比较共同 `.terrain` 输出。

## 工作原理

terrain 高程以 C++ 的 `uint16_t((Float32_height + 1000) * 5)` 编码（有效范围内向零截断）；
未被源覆盖的区域初始值为 `0.0` m。`ctb-tile` 的 Terrain 路径忽略 CLI 的 resample 算法，
固定使用原版 Average 路径；GTiff 路径则使用所选的 GDAL 算法。Terrain Average 会过滤
`NaN`、`±inf` 和与当前采样层声明 NoData 精确相等的样本；只要目标源窗口内有有效样本，
就计算有效样本加权平均，否则输出海平面 `0 m` 并保持水掩模默认全陆地。GeoTIFF 和 VRT
声明的数值 NoData 都按同一规则处理。网格与遍历逻辑位于
[`src/grid.rs`](src/grid.rs) 和 [`src/tileset.rs`](src/tileset.rs)。

## 状态

本项目为进行中的行为对齐移植。已实现原版的库模块与四条 CLI 路径，并持续以 C++ CTB（固定于
commit `d9c29b2`，配合 GDAL 3.11.4）为基准程序做差分验证。当前工作见
[TODO.md](TODO.md)，项目范围与文档约定见 [TECHNICAL_PLAN.md](TECHNICAL_PLAN.md)。

## 致谢

本项目以 ahuarte47/cesium-terrain-builder （而非 geo-data/cesium-terrain-builder） 的 C++ 实现为唯一行为基准进行重写。

## 许可证

MIT

# TODO

## P79：Pooled 地形瓦片行优先调度优化（P0）

1. [x] 在技术方案第 15 节明确行优先执行顺序契约、接口范围与验证策略。
2. [x] 在 `src/tileset.rs` 实现 `order_pooled_tiles_row_major`，接入 `write_heightmap_tileset_with_progress` 与 `write_heightmap_tileset_with_factory`，并补充单元测试。
3. [x] 执行 `cargo fmt --all -- --check`、`cargo test` 与 Release 构建。
4. [x] 对比改前基线验证 `guangxi_8_cities.tif`（11,589 瓦片）解压载荷与 `layer.json` 逐字节一致，并复测广西/喜马拉雅/Copernicus 耗时、I/O 读放大与峰值内存，记录验证结论。

## P78：广西单行条带 LZW 重投影 DEM 性能分析

1. [x] 在独立分支 `bench/guangxi-strip-profile` 提交 P77 复测基线记录，并补充第 14 节性能分析方案。
2. [x] 按 zoom 级别拆分测算 `demo/guangxi_8_cities.tif`（z12→z0）的耗时、CPU 与内存分布，定位高/低 zoom 各自占比。
3. [x] 开展线程数（`-c` 与 `RAYON_NUM_THREADS`）对照实验与 I/O 读放大统计（`rchar`/`syscr`），定位解码、缓存、重投影与线程争用瓶颈。
4. [x] 结合源码读取与缓存逻辑分析根因，整理量化结论与候选优化方向并写入技术方案（不修改生产代码）。

## P77：复测 C++ 与 Rust 性能对齐（Roadmap 第 3 项）

1. [x] 汇总近期 GitHub Actions `ctb-benchmark` CI 实测结果（含 P74 前后对比）。
2. [x] 在临时目录源码构建 C++ CTB 0.4.1（`d9c29b2`）Release 版与当前 Rust Release 版 `ctb-tile`。
3. [x] 在本机多份真实 DEM（Copernicus COG、Himalaya DEM、广西 8 市 UTM DEM）上同参数对比耗时、峰值 RSS、瓦片数及解压载荷一致性。
4. [x] 在技术方案与 TODO 中记录复测数据与结论，评估 Roadmap 第 3 项是否达成。

## P74：低级别大窗口地形切片共享单遍扫描

1. [x] 扩展 `RasterSource` 默认方法（`preferred_block_size`、`sampling_sample_bytes`）并在 `GeoTiffRasterSource` 与 `CachedRasterSource` 实现。
2. [x] 在 `src/terrain_sampling.rs` 实现多级别共享单遍条带扫描、状态与条带内存上限控制、并行像元累加及早完成回调。
3. [x] 在 `src/tileset.rs` 接入共享扫描分流（高 zoom 小窗口沿用原池，低 zoom 大窗口走共享单遍扫描，保持 `--resume`/进度/小图工厂打开次数不变）。
4. [x] 补充单元与集成测试，验证各类样本类型、NoData、投影越界、强制分条带/分批、单遍读取计数与错误传播。
5. [x] 在 `big.tif`（27000×22000）与 `huge.tif`（81000×66000）上逐瓦片校验解压载荷字节一致，记录加速比与峰值 RSS，并运行全目标测试。

## P73：升级 TIFF 读取依赖并复测大栅格

1. [x] 核对上游发布版本，使用 Cargo CLI 升级并验证锁文件。
2. [x] 用同规格 Float32 GeoTIFF 复测第 0、4、9 级瓦片，验证整窗上限和分块读取。
3. [x] 执行全目标测试，记录版本和验证结果。

## P68：英文主 README 与 GitHub 项目描述

1. [x] 将主 README 改为英文，并新增可互相跳转的中文 README。
2. [x] 将 GitHub 项目描述改为英文，并核对两种语言的项目范围一致。

## P62：Terrain 切片耗时优化

1. [x] 记录基线并定位热点。
2. [ ] 核对 C++ 实现并验证候选改动。
3. [ ] 复测耗时、峰值 RSS 和瓦片，运行全目标测试并提交。

## P63：升级 TIFF 读取依赖并复测 CI

1. [x] 升级并核对依赖解析。
2. [x] 验证兼容性并提交推送。
3. [x] 检查 CI benchmark 汇总。

P62 的内联候选在 12–6 级本地样本上中位耗时从 16.44 秒降至 15.94 秒。
为独立评估依赖升级，P63 提交未包含该候选。

## P64：升级其余直接依赖并复测 CI

1. [x] 查询版本并通过 Cargo CLI 升级。
2. [x] 验证锁文件和全目标测试并提交。
3. [x] 推送并比较 CI benchmark。

## P65：本地试验 Quick XML 0.42

1. [x] 建立本地分支和旧版基线。
2. [x] 升级依赖并适配 VRT 读取接口。
3. [x] 对照性能与瓦片内容，统计并提交改动。

## P66：扩大 Quick XML 本地样本

1. [x] 筛选较大可用的 VRT 瓦片样本。
2. [x] 交错复测并记录差分结果。

## P67：Terrain NoData 掩模处理

1. [x] 更新 Terrain 行为文档和本计划。
2. [x] 新增 NoData 单元与集成失败测试。
3. [x] 在 Terrain pooled average 路径携带当前采样层 NoData，并过滤样本。
4. [x] 验证 `/tmp` 最小 Float32 GeoTIFF、直接源与缓存源结果一致。
5. [x] 分阶段提交，并执行格式和全目标测试。

`cargo clippy --all-targets -- -D warnings` 因既有 `src/geotiff.rs`、
`src/sampling.rs` 和 `src/terrain.rs` 中的 10 个 lint 失败；相关文件未经授权未修改。

## P68：低级别地形瓦片投影越界

1. [x] 用 EPSG:4545 GeoTIFF 复现两种瓦片网格的第 0 级投影错误。
2. [x] 按单点有效性计算地形平均采样窗口及像元。
3. [x] 验证低级别瓦片写出，并检查源数据覆盖区的高程。

## P69：地形 layer.json

1. [x] 确定接口和元数据来源。
2. [x] 实现并测试可复用的元数据写入接口。
3. [x] 接入桌面程序并验证。

## P70：CLI 地形元数据选项

1. [x] 确定默认行为和禁用参数。
2. [x] 接入命令行并验证两种输出行为。

## P71：地形格式与压缩选项

1. [x] 记录格式、采样、压缩与验证策略。
2. [ ] 实现覆盖完整瓦片的地理定位采样和自适应 quantized-mesh 编码。
3. [ ] 贯通格式、gzip、元数据和桌面任务参数。
4. [ ] 验证格式与压缩组合、接缝、简化及既有行为。
5. [ ] 更新中英文说明。

## P72：桌面 Mesh 支持 EPSG:4545 低级别瓦片

1. [x] 记录坐标转换契约与验收范围。
2. [x] 复现第 0 级 Mesh 错误并接入公开的 warp 坐标转换。
3. [x] 验证两种网格的根瓦片、细级别高程、错误传播和 Heightmap 回归。
4. [x] 通过桌面导出验证根瓦片与 `layer.json`。

## P75：VRT 读取正确性

1. [x] 修复 Float32 VRT 采样类型并验证样本、NoData（#7）。
2. [ ] 修复非零请求窗口的局部下标，验证跨源和跨缓存块窗口（含重复读取）（#8）。
3. [ ] 修复声明 NoData 的未覆盖像元和全空窗口并验证（#9）。

4. [x] 按评审意见补充窗口边界校验及嵌套 VRT NaN NoData 跳过行为的回归测试（#9）。
5. [ ] 通过 CI 验证新增回归测试和格式检查。
6. [ ] 合并 #8 的窗口偏移与 #9 的 NoData 行为并验证非零起点部分/全未覆盖窗口。

## P76：VRT 合成与地形瓦片生成修正

1. [x] 在 `src/vrt.rs` 中解码 XML 实体/字符引用/CDATA 并拒绝旋转或倾斜的 GeoTransform，补充回归测试。
2. [x] 在 `src/tileset.rs` / `src/terrain_sampling.rs` / `src/terrain.rs` 中统一投影覆盖范围规划、防止 child zoom 溢出、校验 Terrain 最小尺寸与 4,225 高度值长度。
3. [x] 替换 `ctb-rs` 占位入口为工具总览，更新中英文 README（含 profile 默认值、CLI 限制与 Rust 1.88+ MSRV 说明）并清理 Clippy 警告。
4. [x] 通过 `cargo fmt --all -- --check`、`cargo test --locked` 与 CI 验证。

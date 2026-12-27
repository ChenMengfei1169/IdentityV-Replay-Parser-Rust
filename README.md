# IdentityV-Replay-Parser-Rust

这是 [ChenMengfei1169/IdentityV-Replay-Parser](https://github.com/ChenMengfei1169/IdentityV-Replay-Parser)（Python / Tkinter 实现）的 Rust 重构版本。核心解析逻辑与界面全部用 Rust 重写，不依赖 Python 运行时；另提供原生 Rust 桌面界面（`egui` / `eframe`），复用同一套解析与归档代码。

## 功能

- 解析录像目录，读取 `game_info.txt`，输出对局时间、模式、地图、逃生人数和错误列表。
- CLI 支持导出 CSV / JSON 统计、按条件过滤录像、导出 ZIP 和导入 ZIP。
- GUI 支持录像列表、搜索排序与筛选、详情窗口、玩家天赋页、统计导出、ZIP 导出/导入和活动日志。
- 对局分析窗口：读取 `battle_frames_snapshot_*.txt`，还原玩家位置、朝向与行为时间线；支持时间轴播放、倍速跳转和玩家行为折叠列表。
- 分析图展示：实时位置、走线图、散点图、热力图；内置多张地图的平面图/雷达图与多楼层切换，支持旋转、镜像、等比/铺满、缩放平移以及导出 PNG 图片。
- ZIP 导出支持 `--compression-level 0..=9`（GUI 也可选择等级），默认 6。
- 自动识别 `<root>/<hash>` 和 `<root>/<account>/<hash>` 两种录像目录结构。

与上游 Python 版的主要差异：

- Python 版 ZIP 导出没有压缩等级参数；Rust 版新增该参数。
- `vmap.txt` 使用 pickle protocol 2，上游 CPython 写 protocol 5；反序列化后的内容一致。
- ZIP 字节流不同，因为底层 DEFLATE 实现和文件时间戳策略不同；成员名、大小、CRC 和解压内容一致。

## 构建

CLI 与核心库需要 Rust 1.85+；GUI 使用 `eframe` 0.38，需要 Rust 1.95+。Windows 10/11 上使用 OpenGL 渲染，当前已在 `x86_64-pc-windows-msvc` 验证。

默认构建会编译 C 版 `libdeflate` 和 `mimalloc`，需要 MSVC Build Tools 或 gcc：

```bash
cargo build --release
```

产物：

- `target/release/IdentityV_Replay_Parser_CLI.exe`
- `target/release/IdentityV_Replay_Parser_GUI.exe`

没有 C 工具链时可用纯 Rust 构建；ZIP 仍然合法，但压缩字节流会不同：

```bash
cargo build --release --no-default-features
```

## 使用

### 命令行

```bash
# 解析并列出所有录像
IdentityV_Replay_Parser_CLI.exe parse "D:\...\video"

# 导出统计，按条件过滤
IdentityV_Replay_Parser_CLI.exe parse "<root>" --export-csv stats.csv --filter result=0跑
IdentityV_Replay_Parser_CLI.exe parse "<root>" --export-json stats.json --filter map=红教堂

# 导出 ZIP；等级 0 最快，9 体积最小，默认 6
IdentityV_Replay_Parser_CLI.exe export "<root>" -o ./backup
IdentityV_Replay_Parser_CLI.exe export "<root>" -o ./fast-backup --compression-level 4
IdentityV_Replay_Parser_CLI.exe export "<root>" --hash <哈希> -o ./single --force

# 导入 ZIP 并更新 vmap.txt；根目录请使用账号目录
IdentityV_Replay_Parser_CLI.exe import "<账号目录>" "./backup/xxx.zip"
```

过滤键：`mode`、`date`、`time`、`result`、`map`（子串包含），`escape`（整数相等）。

### 图形界面

直接运行 `IdentityV_Replay_Parser_GUI.exe`。选择录像根目录后点击「解析录像」，导出目录默认填为该目录下的 `replay_exports`。列表支持搜索、排序和筛选；双击录像可查看详情与玩家天赋。详情页可打开「对局分析」窗口，在地图上查看实时位置、走线图、散点图、热力图，并支持播放时间轴与导出图片。

压缩等级滑块在导出路径旁边，设置保存在可执行文件旁的 `config.json`。勾选「覆盖已有文件 / 文件夹」后会替换同名 ZIP 或导入目标目录。导入 ZIP 时应选择账号目录，以便更新对应的 `vmap.txt`。

快捷键：`Ctrl+R` 刷新、`Ctrl+E` 导出所选、`Ctrl+Shift+E` 导出全部、`Ctrl+F` 搜索。

## 实现

```text
src/
  value.rs       Python 对象模型的动态值类型
  names.rs       地图、模式、天赋名称映射表
  pickle.rs      Python pickle 协议 0–5 读取/写入
  pickle_ops.rs  pickle 与快速读取器共用的底层操作
  fast_pickle.rs 战斗快照的 arena 快速解析器（失败回退到通用 pickle）
  zip.rs         自研 ZIP 读写与流式导出
  core.rs        ReplayParser、目录发现、vmap 更新
  export.rs      ZIP 导出/导入、CSV/JSON 统计、过滤器
  cli.rs         CPython argparse 兼容的 CLI 前端
  battle_log.rs  战斗快照读取、玩家轨迹与行为时间线
  text.rs / log.rs / sys_time.rs / thread_priority.rs  公共辅助
  gui/           原生桌面界面
    app.rs               主窗口、详情窗口、对局分析窗口
    maps.rs              内置地图资源与解码缓存
    projection.rs        世界坐标到地图图片的投影
    analysis_image.rs    分析图（实时位置/走线/散点/热力）渲染与导出
    jobs.rs / config.rs / fonts.rs / main.rs
assets/maps/     内置地图平面图与雷达图
```

关键点：

- `Value` 用引用计数枚举模拟 Python 对象图；`Dict` 用 `Vec<(Value, Value)>` 保持插入顺序。
- pickle 读取器覆盖录像文件实际出现的操作码子集，并处理 `ObjectId`、`_codecs.encode` 和 `set`。
- ZIP 读写不依赖 zip crate；导出按原顺序并行压缩，结果经有界队列流式写入临时文件，关闭时原子发布。
- 批量解析并行执行，日志按目录顺序回放；CLI 短任务使用作用域线程池。
- 战斗快照按分片并行解码，快速路径先扫描 arena 模型，遇到不支持的 opcode 时回退到通用 `Value` 解析；分析图的走线/散点/热力按当前可见区域和屏幕分辨率实时栅格化，放大后依然清晰。
- `cli.rs` 复刻 CPython `argparse` 的帮助、usage 折行和错误输出路径；Windows 输出保持 CRLF。

## 验证与性能

测试数据：57 个有效录像、1532 个文件、716,103,218 B，其中 `game_info.txt` 共 1,061,807 B。

使用 Python 原项目 `.venv`（Python 3.14.6）直接运行 `IdentityV_Replay_Parser_CLI.py`，与 Rust 版在同一机器实测。Python CLI 不经过 PyInstaller 打包；数据已通过预热读入磁盘缓存后交替计时。每用例预热 1 次，再测 10 次（`export` 测 5 次）：

| Case                  | Python median | Rust median |   Speedup |
|-----------------------|--------------:|------------:|----------:|
| `parse`               |       0.276 s | **0.069 s** |  **4.0×** |
| `parse --export-csv`  |       0.273 s | **0.071 s** |  **3.8×** |
| `parse --export-json` |       0.275 s | **0.072 s** |  **3.9×** |
| `export` (all ZIPs)   |      14.290 s | **9.758 s** | **1.46×** |

完整范围：Python/Rust 的 `parse` 为 0.263–0.293 s / 0.066–0.072 s；`parse --export-csv` 为 0.264–0.303 s / 0.068–0.078 s；`parse --export-json` 为 0.265–0.289 s / 0.070–0.077 s；`export` 为 14.055–16.049 s / 9.475–10.913 s。批量导出每次使用新的空输出目录，避免已有文件干扰计时。

一致性：

- 解析列表 57/57 逐行一致。
- CSV 10/10、JSON 10/10 逐字节一致。
- ZIP 文件名集合、成员名、成员大小和解压内容一致；57 个 ZIP 全部通过 SHA-256 对比。
- 五轮导出均为 57 个 ZIP；ZIP 总体积稳定为 Python 175,421,798 B，Rust 177,011,611 B，原因是 DEFLATE 实现不同。

`cargo test` 当前 94 个单元测试全部通过。

## 许可

沿用上游项目的许可（见 `LICENSE`）。

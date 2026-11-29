# IdentityV-Replay-Parser-Rust

这是 [ChenMengfei1169/IdentityV-Replay-Parser](https://github.com/ChenMengfei1169/IdentityV-Replay-Parser)（Python / Tkinter 实现）的 **Rust** 重构版本。核心解析逻辑与界面全部用 Rust 重写，**不依赖 Python 运行时**。默认构建会编译两个 C 组件：`libdeflate`（内置 SIMD 的 DEFLATE 实现）和 `mimalloc`（面向大量小对象分配的分配器）；同时保留纯 Rust 的 `zlib-rs` 与系统分配器回退，可用 `--no-default-features` 构建。

行为目标是**与原 Python 版本逐字节等价**：解析结果、CSV/JSON 统计、ZIP 导出与导入、`vmap.txt` 语义、CLI 帮助与错误信息都与上游一致。

此外提供一个原生 Rust 桌面界面（`egui` / `eframe`），用于日常浏览和整理录像；它复用同一套 `idv` 解析与归档代码，不依赖 Python 或 Tkinter。

---

## 与上游的对应关系

| 上游 Python | 本移植 Rust |
| --- | --- |
| `idv_replay_core.py` | `src/value.rs` / `names.rs` / `pickle.rs` / `core.rs` 等组成的 `idv` 库 |
| `IdentityV_Replay_Parser_CLI.py` | `src/main.rs` → `IdentityV_Replay_Parser_CLI.exe` |
| `IdentityV_Replay_Parser_GUI.py`（Tkinter） | `src/gui/` → `IdentityV_Replay_Parser_GUI.exe`（原生 egui 界面） |

---

## 目录结构

```
Cargo.toml
src/
  main.rs      可执行入口（10 行）
  lib.rs       库根
  value.rs     动态值模型（对应 Python 的任意对象：dict / list / set / tuple / bytes / ObjectId）
  names.rs     地图、模式、天赋名称映射表
  text.rs      UTF-8 路径处理、文件名净化、显示宽度
  log.rs       与 Python logging 同格式的日志
  pickle.rs    Python pickle 协议 0–5 反序列化 / 序列化
  zip.rs       基于 flate2 的 ZIP 读写（自行解析 EOCD 与中央目录）
  core.rs      ReplayParser、ReplayInfo、find_replay_folders、update_vmap 等
  export.rs    ZIP 导出/导入、CSV/JSON 统计、过滤器
  cli.rs       命令行前端（含 CPython argparse 的逐字复刻）
  gui/
    main.rs    原生 GUI 入口与窗口图标
    app.rs     主窗口：目录栏、录像列表、详情与玩家天赋弹窗
    jobs.rs    后台解析 / 导出 / 导入 / 统计任务
    fonts.rs   系统中文字体接入
    config.rs  config.json 读写
```

仓库提供两个二进制：命令行版和一个 GUI，共用同一个 `idv` 库。

### 并发与单遍 IO（性能）

26 个文件、约 13 MB 的对局目录要在「解析」和「压缩」两条路径上各走一遍，原始实现全部串行。现在的分工：

| 阶段 | 做法 |
| --- | --- |
| `parse` | 每局一个任务并行解析，日志按目录顺序回放，输出与串行完全一致 |
| `export` | 所有对局的**所有文件**摊平成一张压缩任务表，多线程逐个「读 → CRC → deflate」；归档按目录顺序单线程组装写出 |
| `import` | 先建目录，再把每个成员直接 inflate 到目标文件（流式，不再整块读进内存后二次写） |
| `pickle` | memo 用稠密 `Vec` 取代 `HashMap`；所有 `EMPTY_LIST` 共享同一句柄；`APPENDS`/`SETITEMS` 直接从栈上搬移并按最终长度预分配，省掉每页一次临时 `Vec` 与多次扩容（分配次数 42 万 → 29 万） |

同机（i5-9300H，4 核 8 线程）同一份合成数据集（56 局 / 1456 文件 / 955 MB，压缩比 33:1，与真实录像的 725 MB / 56 局 / 29:1 同量级）实测，5 次取最小值：

| 用例 | 优化前 | 优化后 | 提速 |
| --- | --- | --- | --- |
| `parse` | 137 ms | 67 ms | 2.0× |
| `parse --export-csv` | 137 ms | 67 ms | 2.0× |
| `parse --export-json` | 139 ms | 69 ms | 2.0× |
| `export`（全部 56 个 ZIP） | 1459 ms | 1195 ms | 1.2× |
| `import`（单个 ZIP） | 151 ms | 121 ms | 1.25× |

`export` 提升有限是因为瓶颈已经落在 deflate 本身：单线程 ~350 MB/s，8 线程 ~1.4 GB/s（3.5× 就封顶在这 4 个物理核上），换 `Compress::compress_vec` 一次成型、预留输出缓冲、复用 zlib 流等方案实测差异都在 ±5% 以内。解析侧并行后 25 ms 已贴近纯 I/O 下限（光读这 1.9 MB 的 `game_info.txt` 就要 8 ms）。

已核对：`parse`/`--export-csv`/`--export-json` 输出逐字节相同，56 个 ZIP 的 1456 个成员 CRC 与内容全部一致，56 局 ZIP 再导入后目录树逐文件 SHA-256 相同、`vmap.txt` 六个分节与全部条目不变。另用故意损坏的 `game_info.txt`（截断 / 缺失 / 非 pickle）比对错误路径：列表、`--show-errors`、`-v` 调试日志（48 行）、退出码、以及 36 个可导出 ZIP 的字节全部与优化前一致；`RAYON_NUM_THREADS` 从 1 到 16 时输出与归档字节同样不变。

---

## 构建

CLI 与核心库需要 Rust 1.85+；GUI 使用 `eframe` 0.36，需要 Rust 1.95+，并在 Windows 10/11 上使用 OpenGL 渲染。当前已在 **rustc 1.97.1 / cargo 1.97.1**、`x86_64-pc-windows-msvc` 上完成构建，使用 2024 edition。

默认构建会通过 `libdeflater` 和 `mimalloc` 编译 C 代码，因此需要可用的 C 工具链（MSVC Build Tools 或 gcc）：

```bash
# 默认：Rust + C libdeflate + C mimalloc
cargo build --release

# 纯 Rust：不依赖 C 工具链，DEFLATE 回退到 zlib-rs，分配器回退到系统分配器
cargo build --release --no-default-features
```

产物：

- `target/release/IdentityV_Replay_Parser_CLI.exe` —— 命令行版本（约 740 KB）
- `target/release/IdentityV_Replay_Parser_GUI.exe` —— 原生桌面界面

### 图形界面

直接运行 `IdentityV_Replay_Parser_GUI.exe`。界面不需要安装 Python；会从 `C:\Windows\Fonts` 加载微软雅黑等系统中文字体。

主要操作：

- 在顶部选择录像根目录（例如 `Documents\video` 或其中的账号目录），点击「解析录像」；程序会自动向下多扫描一层账号目录。导出路径默认填为该目录下的 `replay_exports`，也可手动修改。
- 中间是录像列表，支持搜索、按时间 / 逃生数 / 地图 / 模式 / 哈希排序，以及按逃生人数筛选；双击一条录像打开详情窗口。
- 解析完成后列表立即显示，录像大小由后台线程回填，不会阻塞界面。
- 详情窗口显示对局信息与玩家列表，双击玩家可查看其全部天赋页。
- 顶部按钮行提供「导出为ZIP」「导出全部ZIP」「导出统计数据（CSV / JSON）」和「导入ZIP」。
- 底部是可拖拽高度的活动日志面板，显示解析进度、导出结果与错误信息。
- 快捷键：`Ctrl+R` 刷新、`Ctrl+E` 导出所选、`Ctrl+Shift+E` 导出全部、`Ctrl+F` 搜索。

选择录像目录后，导出目录会自动填为该目录下的 `replay_exports`，仍可手动改成其他位置。勾选「覆盖已存在的文件 / 文件夹」后，同名 ZIP 与导入目标目录会被替换；未勾选时同名 ZIP 会报错，导入会跳过对应录像。目录与窗口设置保存在可执行文件旁的 `config.json`。

录像根目录既可以是直接包含哈希文件夹的账号目录，也可以是账号目录的上一级 `video` 目录；解析和导出都会自动识别。导入 ZIP 时仍应选择账号目录，以便更新该账号对应的 `vmap.txt`。

解析、压缩、导入都在后台线程执行，界面不会因为大批量导出而卡住。窗口最小尺寸约为 880×600。

### 依赖

除 CLI 原有的两个 crate 外，GUI 增加了 `eframe`（egui）、`rfd`（系统文件对话框）和 `serde_json`（配置读写）；默认构建还会编译 C 版 `libdeflate` 与 `mimalloc`：

| crate | 用途 | 说明 |
| --- | --- | --- |
| `libdeflater`（C `libdeflate`） | 默认的 ZIP raw DEFLATE 压缩 | 内置 SIMD，单线程比 zlib-rs 快约 10% |
| `mimalloc`（C） | 默认全局分配器 | 小对象密集的解析路径约提速 13–22% |
| `smol_str` | 内联短字符串 | 22 字节以内的键、ID、玩家名不再单独分配 |
| `flate2`（`zlib-rs` 后端） | ZIP 的 raw inflate、CRC32 和纯 Rust DEFLATE 回退 | `--no-default-features` 时负责压缩 |
| `rayon` | 导出 ZIP 时的并行压缩 | 数据并行，结果与线程数无关 |
| `eframe` / `egui` | 原生 GUI | OpenGL 渲染，自动适配 DPI |
| `rfd` | 文件夹 / 文件选择对话框 | Windows 原生 Common Item Dialog |
| `serde_json` | `config.json` | 保存上次使用的目录和窗口设置 |

默认启用 `native-deflate` 和 `mimalloc-allocator` 两个 feature；没有 C 工具链的环境使用 `--no-default-features` 即可回到纯 Rust 构建，ZIP 仍然合法，只是压缩后的字节流不同。

---

## 命令行用法

与原版完全一致（含 `--help` 文本、usage 折行、错误措辞与退出码）：

```bash
# 解析并列出所有录像（根目录可以是账号目录，也可以是其上一级 video 目录）
IdentityV_Replay_Parser_CLI.exe parse "D:\Program Files\dwrg2\Documents\video"

# 导出统计，按条件过滤
IdentityV_Replay_Parser_CLI.exe parse "<root>" --export-csv stats.csv --filter result=0跑
IdentityV_Replay_Parser_CLI.exe parse "<root>" --export-json stats.json --filter map=红教堂

# 导出为 ZIP（可批量 / 可指定单个哈希）
IdentityV_Replay_Parser_CLI.exe export "<root>" -o ./backup
IdentityV_Replay_Parser_CLI.exe export "<root>" --hash <哈希> -o ./single --force

# 导入 ZIP（自动解压并更新 vmap.txt；根目录请使用账号目录）
IdentityV_Replay_Parser_CLI.exe import "<账号目录>" "./backup/xxx(排位模式-3月5日-20-30-15-0跑-军工厂).zip"
```

过滤键：`mode`、`date`、`time`、`result`、`map`（子串包含），`escape`（整数相等）。

---

## 实现要点

### 动态值模型（`src/value.rs`）

Python 的对象图没有静态类型，Rust 这边用一个带引用计数的枚举来表达；短字符串用 `SmolStr` 内联，避免为每个键和 ID 单独分配：

```rust
pub enum Value {
    None,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(SmolStr),
    Bytes(Rc<[u8]>),
    List(Rc<Vec<Value>>),
    Tuple(Rc<Vec<Value>>),
    Set(Rc<Vec<Value>>),
    Dict(Rc<Dict>),
    ObjectId([u8; 12]),
    Instance(Rc<Instance>),
}
```

`Dict` 用 `Vec<(Value, Value)>` **保持插入顺序**，与 Python 3.7+ 的字典一致——这一点直接影响 CSV / JSON 输出的字段顺序和 `vmap.txt` 的键顺序。容器一律 `Rc` 共享，就地修改走 `Rc::make_mut` 的写时复制。

### pickle 反序列化器（`src/pickle.rs`）

游戏数据是 Python `pickle` 的 **protocol 2** 流。这里从零实现了协议 0–5 的读取器，覆盖测试目录全部真实 `game_info.txt` 中出现的操作码子集，并支持三个全局对象：

- `bson.objectid.ObjectId`（`NEWOBJ` + `_codecs.encode` 的 latin-1 12 字节载荷 + `BUILD`）
- `_codecs.encode`（latin-1 ↔ UTF-8）
- `__builtin__ set`（Python 2 风格的 `REDUCE` 构造）

写入器用于 `vmap.txt`：默认写 **protocol 2**（Python 3 仍能正常 `pickle.load`）。这一点与上游唯一的可观测差异是 `vmap.txt` 的**字节长度**不同；反序列化后的内容完全一致。

> 交叉验证：把 56 个真实 `game_info.txt` 全部反序列化再序列化，用 CPython 做深度规范化后比对，**56/56 完全一致**。

### ZIP（`src/zip.rs`）

不引入 zip crate，直接基于 `flate2` 的 raw deflate/inflate 实现读写，自行解析 EOCD、中央目录与本地文件头，写入 UTF-8 文件名标志（`0x0800`）。

导出时按**目录顺序**收集文件，再用 `rayon` 把「读取 + CRC32 + deflate」并行处理，最后由主线程按原顺序拼接本地文件头。deflate 对固定输入与参数是纯函数，因此无论线程数多少、调度如何交错，产出的 ZIP 字节完全一致——已用两次独立导出对全部 56 个包做 MD5 比对验证（`differing: 0`）。

### argparse 复刻（`src/cli.rs`）

CLI 的帮助与错误输出不是简单模仿，而是照 CPython 3.14 `argparse` 的实现复刻：`HelpFormatter` 的列宽计算（`_action_max_length` → `help_position` → `action_width`）、`_format_usage` 的折行算法、`_parse_optional` 的前缀缩写与短选项簇、`consume_positionals` 的 `nargs` 模式匹配（自写了一个只服务于此的正则子集引擎）、`the following arguments are required` / `unrecognized arguments` / `ignored explicit argument` / `ambiguous option` 等全部错误路径。宽度按 **UTF-8 码点数**统计（`chars().count()`），与 Python `len()` 一致。

两个容易踩的点：

- 选项的 `nargs` 模式串要先剥掉 `"-*"` 与单个 `'-'`（`"(-*A-*)"` → `"(A)"`），否则 `"*"` 会被当成字面量 token。
- CPython 在 Windows 上的 `stdout`/`stderr` 是文本模式，`"\n"` 会写成 CRLF；Rust 侧所有输出都要显式转 CRLF，否则三元组比对逐条全错。

---

## 验证

以下对照测试均以 Python 原版为基准，测试数据为游戏目录里的真实录像（`Documents\video\306779587`，当前 56 个对局 / 1457 个文件 / 725 MB）：

| 项目 | 结果 |
| --- | --- |
| `parse` 列表（全部条目） | 逐字、逐行、顺序一致 |
| CSV 统计 | 逐字节一致（BOM + CRLF） |
| JSON 统计 | 逐字节一致（CRLF、无末尾换行） |
| ZIP 导出（全部条目） | 文件名集合一致；每个 ZIP 的成员名 / 大小 / CRC 全一致 |
| ZIP 导入 | 解压目录树一致；`vmap.txt` 语义（键顺序与全部条目）一致 |
| 过滤器 9 个用例 | 一致（含非法键、非整数 escape 的告警次数） |
| CLI 帮助与错误 83 个用例 | `stdout` / `stderr` / 退出码全部一致（`same 83 diff 0`） |
| 单元测试 | `cargo test` 30 个全绿 |

回归脚本的最终结果是 `FAILS: 0` 与 `same 83 diff 0`。

已知且可接受的差异只有一处：`vmap.txt` 的字节长度不同（CPython 3.14 写 protocol 5，本移植写 protocol 2），反序列化后的内容完全相同。

### 性能

同一台机器、同一份 56 局录像（1457 个文件 / 725 MB）、每用例 1 次预热 + 5 次测量取平均，三方对比：

| 用例 | Python 3.14 | C++26 | Rust |
| --- | --- | --- | --- |
| `parse`（全部对局） | 0.305 s | 0.117 s | **0.094 s** |
| `parse --export-csv` | 0.289 s | 0.117 s | **0.087 s** |
| `export`（全部 ZIP，725 MB 压缩） | 14.556 s | 9.119 s | **3.413 s** |

- 解析路径：比 Python 快约 3.2×，比 C++ 快约 1.2×。省下的是每次构造完整 Python 对象图的开销。
- 压缩路径：比 Python 快约 4.3×，比 C++ 快约 2.7×。差距来自底层 DEFLATE 实现（现在默认是 `libdeflate`），加上 `rayon` 的工作窃取调度比手写线程池更贴合物理核。

### 2026-11 底层优化

- 反序列化：字符串改用 `SmolStr` 内联存储（`Value` 仍为 24 字节），字符串与 bytes 也改为单次分配；栈 / memo 预分配后，每轮小分配从约 12.05 万降到 6.97 万。
- 分配器：默认切换到 C `mimalloc`，反序列化 31.2 ms → 21.3 ms，57 局并行解析 29.3 ms → 21.6 ms。
- 导出：默认 DEFLATE 从 `zlib-rs` 切换为 C `libdeflate`，同一数据集单线程压缩从约 10.5–11.2 s 降到 9.1–9.9 s；并行导出受磁盘 I/O 限制，整体提升较小。
- 已验证导出的 ZIP 可被系统解压工具正常读取，抽查 28 个成员文件的 SHA-256 与源目录一致。

> ZIP 的**字节**与 Python 版不同（文件时间戳与属性字段的取值策略不同，且底层 DEFLATE 实现的输出流与 zlib 不逐字节相同但都合法）；成员内容、大小与 CRC 完全一致，这是回归脚本实际比较的层级。

---

## 许可

沿用上游项目的许可（见 `LICENSE`）。

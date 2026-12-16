# PSD2Unity Headless

PSD2Unity Headless 是一个用 Rust 编写的命令行工具，将设计师交付的分层 PSD 转换为 Unity 导入器使用的结构 JSON、切图和字体清单。已有稿件优先离线导出，Windows 上可由本机 Photoshop COM 渲染部分复杂图层。新稿可从布局 JSON 和素材出发，通过本机 **PhotoCraft CLI** 生成可编辑 PSD，再从保存后的 PSD 导出 Unity 文件。

| 任务 | 命令 | 适用场景 |
| --- | --- | --- |
| 导出已有 PSD | `export` | 批量生成 Unity 导入包，可选择项目档或 Photoshop Digest 兼容档。 |
| Windows 拖放 | `drop` | 将 PSD 或目录拖到 EXE，按源目录的稿件数量就地出包或归档。 |
| 生成分层 PSD | `build` | 使用布局、图片和系统字体生成可编辑稿件，同时出 Unity 包和预览。 |
| 验收导出包 | `verify` | 用同一源 PSD 的真实 Digest 包逐项比对结构、字体和切图。 |
| 恢复中断的发布 | `recover` | 在目标目录中恢复旧产物或完成发布清理。 |

## 下载与运行

从发布页下载 Windows x64 ZIP 并完整解压。包内包含 `psd2ui-headless.exe`、PowerShell 启动器、说明和合成示例。离线导出只需 EXE 和受支持的 PSD。PhotoCraft CLI、Photoshop 和 Unity 导入器需在对应流程中单独准备。[GitHub Releases](https://github.com/lalanbv/PSD2Unity_Headless/releases/latest)

下载同名的 `.zip.sha256` 文件后，在下载目录比较 ZIP 的实际 SHA-256 和发布值。命令输出 `True` 表示两者一致。

```powershell
$zip = '.\PSD2UI-Headless-0.1.16-win-x64.zip'
$expected = (Get-Content -LiteralPath "$zip.sha256" -TotalCount 1).Split(' ')[0]
(Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash -eq $expected
```

## 交给远程执行

在有终端和文件权限的 Windows x64 环境解压完整 ZIP。已有 PSD 可直接调用 `psd2ui-headless.exe export`。使用同目录的 PowerShell 启动器时，传入 `-NoDialog -InputPath` 可直接运行。离线导出可使用独立 EXE。需要原生渲染时，执行环境需安装可通过 COM 调用的 Photoshop。生成新稿还需要授权素材、布局 JSON、实际字体和本机 PhotoCraft CLI。

## 快速开始

在工具目录打开 PowerShell。有成品 `psd2ui-headless.exe` 可直接使用。从源码编译用 `cargo build --locked --release`（Rust ≥ 1.88）。`Invoke-Psd2Ui.ps1` 优先使用同目录的 EXE。在源码目录运行时，从普通构建和一键打包的构建产物中使用较新的 EXE。离线导出已有 PSD 可直接读取文档中的像素和文字数据。生成新 PSD 时需要 PhotoCraft 和布局指定的系统字体。

在 Windows x64 的源码目录运行 `OneClickPackage.cmd` 可生成 ZIP 及 SHA-256 校验文件，输出在 `release/` 下。

### 在 Windows 资源管理器中拖放

把一个或多个 PSD 拖到 `psd2ui-headless.exe` 上即可导出。拖整个文件夹会处理其直接包含的 PSD。每个源目录在处理开始前清点一次，按当时直接包含的 PSD 数量决定位置。

| 源目录 | PSD 和 Unity 产物的位置 |
| --- | --- |
| 只有一个 PSD | 直接在该 PSD 旁生成结构 JSON、切图和字体清单。 |
| 有多个 PSD | 每份选中的 PSD 各建一个同名子目录，导出成功后把原 PSD 和已有的 `.psd.meta` 移进去。 |

拖放按每份稿的图层结构选档。含项目组件的稿件直接使用 `project-complete`。其他稿件先用 `digest-resource-names`，包含带导出标记的可见参考图。遇到图层兼容错误或缺少导出层时切到 `project-complete` 重试，并在回执的 `compatibilityFallback` 中记录原因。需要原生渲染时，Windows 拖放会自动尝试本机 Photoshop。遇到同名 PSD 冲突、文件占用或兼容重试失败时，该稿留在原路径，批次继续处理其他选中的稿件。已有同名目录中的副本通过旧回执和哈希确认归属后可替换。使用 `psd2ui-headless.exe drop <PSD 或目录>` 可运行相同流程。

### 命令行导出和建稿

```powershell
# 单稿，产物落在 D:\UI\Lobby\
.\Invoke-Psd2Ui.ps1 -NoDialog -InputPath 'D:\UI\Lobby.psd'

# 批量处理目录直接包含的 PSD
.\Invoke-Psd2Ui.ps1 -NoDialog -InputPath 'D:\UI'

# 混合多个文件和目录，加 -Recursive 搜索子目录中的 PSD
.\Invoke-Psd2Ui.ps1 -NoDialog -InputPath @('D:\UI\Lobby.psd', 'D:\OtherUI') -Recursive

# 单个生成：可直接跑自带的合成示例
.\Invoke-Psd2Ui.ps1 -Mode Build -InputPath '.\examples\Demo.layout.json' -PhotoCraft 'E:\PhotoCraft\photocraft-cli.exe'

# 批量生成：只扫描 *.layout.json，亦可传多个具体文件
.\Invoke-Psd2Ui.ps1 -Mode Build -InputPath 'D:\UI\Layouts' -Recursive -AssetRoot 'D:\UI\ApprovedArt' -PhotoCraft 'E:\PhotoCraft\photocraft-cli.exe'
```

没有指定 `-InputPath` 时弹出可多选的文件选择框。加 `-SelectFolder` 可选择目录。PowerShell 启动器的 `Build` 模式省略 `-Out` 时写入 `runs/` 下的独立批次目录。生成模式也可设置 `PHOTOCRAFT_CLI`，或将 `photocraft-cli` 加入 `PATH`。环境禁用 PowerShell 脚本时可直接使用 EXE。

```powershell
.\psd2ui-headless.exe export 'D:\UI\Lobby.psd'
.\psd2ui-headless.exe export 'D:\UI' --recursive --out 'D:\Bundles\export-1'
.\psd2ui-headless.exe build '.\examples\Demo.layout.json' --photocraft 'E:\PhotoCraft\photocraft-cli.exe' --out 'D:\Bundles\demo-1'
```

在 `project-safe` 中可显式读取智能对象的已保存像素。`project-complete` 已包含此能力。

```powershell
.\psd2ui-headless.exe export 'D:\UI\Lobby.psd' --profile project-safe --use-smart-object-cache
.\Invoke-Psd2Ui.ps1 -NoDialog -InputPath 'D:\UI\Lobby.psd' -Profile project-safe -UseSmartObjectCache
```

终端和 `export-manifest.json` 会记录使用缓存的完整图层路径。缺少缓存、缓存没有可见像素或图层包含其他不支持的特性时，该稿会报错。画面更新后需要在 Photoshop 保存 PSD，以便导出读取最新的缓存。

省略 `--out` 时，`D:\UI\Lobby.psd` 保留在原位，并随导出产物复制到 `D:\UI\Lobby\`。输入已经在同名目录时，直接用其中的原稿。重跑会刷新三件套并移除旧切图，保留预览、素材清单和仍匹配的 Unity `.meta`。目录里有不同内容的同名 PSD 时，仅在回执及校验值确认它是本工具生成且未经修改的副本后才更新。使用 `--recursive`（`-Recursive`）会扫描子目录，也包括 `.psd-assets` 中保存的嵌套 PSD。扫描同时找到原稿和带有对应回执的副本时，优先处理原稿。

需要集中归档时，用 `--out`（PowerShell 对应 `-Out`）指定一个尚不存在的批次目录。多个同名稿件使用 `稿名 (2)/` 等目录隔离。批次目录包含 `batch-report.json`，默认的同名目录模式通过终端汇总，并在每个包里写入 `export-manifest.json`。批量顺序处理，单稿失败后继续下一份。退出码 `0` 表示全部成功，`1` 表示至少一份失败，`2` 表示参数或任务初始化失败。

导出失败时，终端和 `batch-report.json` 会列出该稿检查到的图层错误和完整路径。按钮报错会附上对应修法。修正后重新导出即可发布该稿的完整产物。

导出先在本地暂存并校验。更新已有包时，先备份旧回执和 Unity 结构 JSON，再替换切图与字体。多稿拖放还会移动原 PSD 和已有的 Unity `.meta`。这些文件到位后，才依次发布新结构和回执。每次发布只允许一个进程写入目标目录。导出和恢复期间，请保持源稿和目标目录稳定，并在结束后再导入 Unity。

从 0.1.8 开始，报告有待恢复的发布时，请退出占用相关文件的程序，对承载该包的目标目录运行：

```powershell
.\psd2ui-headless.exe recover 'D:\UI\Lobby'
```

回执未发布时会恢复旧产物，并将拖放移动的原 PSD 和 `.meta` 放回源目录。回执已经发布时会核对 PSD 校验值和结构依赖，再清理备份。恢复可重试，退出码 `0` 表示恢复成功或没有待恢复的发布，`1` 表示仍有文件占用、冲突或校验失败。恢复失败时保留 `.psd2ui-publish` 中的日志和备份。0.1.7 及更早版本的备份没有步骤日志，需要按原路径核对。强制终止可能另外留下 `.psd2ui-*` 暂存目录。该流程覆盖进程中断和文件占用，断电及文件系统损坏需要从独立备份恢复。

Windows 建稿每请求最多 90 秒，单稿 PhotoCraft 会话最多 300 秒。会话结束时回收进程和管道。Rust 后续回读和编码另计。

## Digest 对照与验收

命令行 `export` 默认按输入自动选档，PowerShell 启动器对应 `-Profile auto`。含项目组件的稿件使用 `project-complete`，其他稿件先用 `project-safe`，遇到图层兼容错误或缺少导出层时用 `project-complete` 重试。需要指定规则时用 `--profile`（PowerShell 对应 `-Profile`）。`build` 默认使用 `project-safe`。从 0.1.16 起可加 `--profile project-complete` 或 `-Profile project-complete` 直接生成保留 PSD 坐标的项目包。

| 档位 | 使用场景 | 导出规则 |
| --- | --- | --- |
| `project-safe` | 常规分层 PSD | 切图按改名 JSX 去掉首个 `Img` 并处理文件重名。必要时包一层画布。同级节点名称冲突会报错。 |
| `project-complete` | 批量导出项目旧稿和规范化 PSD | 保留 PSD 画布坐标、页签、列表及独立模板中默认隐藏的状态。自动启用智能对象的已保存像素缓存。无法还原成 Unity 文字的复杂文字按图层像素输出为切图，回执以 `rasterized_text` 记录图层路径。 |
| `digest-resource-names` | 对照 `Psd 2 Unity Pro - Digest.resource-names.jsx` | 只移除独立图资产路径的首个 `Img`，保留节点名和父组；匹配该 JSX 的同层重名与切图文件冲突编号。 |
| `digest-jsxbin` | 对照原 `Psd 2 Unity Pro - Digest.jsxbin` | 保留图资产路径的 `Img`；匹配原脚本的同层同类型重名编号。 |

两个 Digest 档保留原始根层和可见、带导出标记的参考层，并沿用原脚本在组边界碰到零坐标时漏写或遗留旧边界的行为。回执标为 `digest_legacy_group_bounds`。两个项目档均接受 `--exclude` 和 `--use-smart-object-cache`。`digest-jsxbin` 要求 `=Button` 使用图组，`digest-resource-names` 也支持可见像素的单层 `=Button`。Digest 档遇到不支持的图层特性或无效的按钮状态定义时会返回对应图层路径。

显式选择 `project-complete` 时，EXE 需要新的 `--out` 目录，将每份物理 PSD 发布到独立子目录。PowerShell 启动器省略 `-Out` 时会在工具目录的 `runs/` 下创建独立批次。默认档自动选中 `project-complete` 时，仍按所用入口的目录规则发布。

`project-complete` 可离线导出纯 RGB 颜色填充且关闭矢量描边的独立形状层。工具校验 PSD 中保存的颜色和透明度像素，按画布边界裁切并应用图层不透明度，回执用 `vector_shape_cache` 记录使用缓存的图层。

Windows 自动档和拖放先尝试离线导出。该稿的全部图层错误均可通过原生渲染处理时，工具才调用本机 Photoshop COM 处理临时 PSD 副本。命令行可传 `--offline`（PowerShell 对应 `-Offline`）全程离线。手动选择 `project-complete` 时，可加 `--photoshop`（`-Photoshop`）启用相同的渲染回退。在自动档显式传 `--photoshop` 时，命令行 `export` 会直接按 `project-complete` 检查图层。回执以 `photoshopLayerRendering: "used"` 记录是否调用 Photoshop。Photoshop 忙碌而拒绝 COM 调用时最多重试 30 秒。COM 类未注册时会报告 HRESULT 和启动提示。调用失败或超时时会保留离线导出的原始图层错误，并报告 Photoshop 驱动最后到达的阶段。超时后会终止本次导出的驱动进程，Photoshop 会话由用户管理。使用同一 Photoshop 实例的批次请依次执行。

```powershell
.\Invoke-Psd2Ui.ps1 -NoDialog -Profile project-complete -Photoshop -InputPath 'D:\UI' -Recursive -Out 'D:\Bundles\project-complete-1'
.\psd2ui-headless.exe export --profile project-complete --photoshop --recursive --out 'D:\Bundles\project-complete-2' 'D:\UI'
```

```powershell
# 用指定的改名 JSX 规则导出，批量可再传其他 PSD 或目录
.\Invoke-Psd2Ui.ps1 -NoDialog -Profile digest-resource-names -InputPath 'D:\UI\Lobby.psd' -Out 'D:\UI\headless-check'

# 参考目录须来自同一份源 PSD，用所选 Photoshop 脚本在干净目录中实际导出
.\psd2ui-headless.exe verify --reference 'D:\UI\Photoshop\Lobby.psd' --candidate 'D:\UI\headless-check\Lobby\Lobby.psd'
```

`verify` 只读：核对源 PSD 字节、完整 JSON 字段与子层顺序、字体出现顺序、切图文件集合与大小写、裁切尺寸以及逐像素解码 RGBA。只忽略 JSON 排版和键的排列、字体文本的行尾/BOM、Unity 的 `.meta`；不做 ICC 色彩转换，也不验证 Sprite 导入或 Prefab。`--bytes` 额外要求 JSON、字体和切图文件本身逐字节相同。任一不符退出 `1`；缺少参数由 CLI 返回 `2`。参考包来源由验收者确认，回执标明 `headless` 的产物不能作 Photoshop 参考；离线包成功不等于 Photoshop 验收成功。要求逐字节一致时应以 Photoshop 原脚本直接产物为准，不能以重新编码的 PNG 或 JSON 代替。

## 布局输入

拷贝 `examples/Demo.layout.json` 作为工作模板，用授权素材替换 `examples/assets/` 中的合成测试图。文件名须以 `.layout.json` 结尾。每份布局为一个独立页面或状态；**明确的布局和素材是输入，不从合成截图推断图层**。

| 字段 | 说明 |
| --- | --- |
| `canvas` | 策划给出尺寸时填 `{"width":1440,"height":3200}`，宽高须同时填写，均为正整数。只有方向时用 `{"orientation":"portrait"}` 生成 1080×1920 或 `{"orientation":"landscape"}` 生成 1920×1080。可同时填方向和相符的宽高。方稿仅填宽高。每稿单独排版和校验，坐标、字号、切图按实际像素输入。 |
| `version`、`layers` | 固定 `version: 1`。省略 `canvas` 时用横版 1920×1080、72 PPI。`layers` 和组内 `children` 都按**底→顶**排列；输出结构按 Digest 的**顶→底**遍历。 |
| `kind: "group"` | 元素归各自部件组。`Btn…=Button` 的直接子层仅用 `Normal`、`Highlighted`、`Pressed`、`Disabled`；默认只显示 `Normal`，隐藏状态也导出。 |
| `kind: "image"` | `name`、`asset`、`x`、`y`；PNG/JPEG，只读授权根内相对路径，拒绝绝对路径、`..` 和解析到根外的链接。`x/y` 是图像左上整数坐标。可选 `size: [宽,高]` 显式缩放；清单记录输入、输出尺寸、过滤算法及是否非等比。仙剑用等比、经确认的裁切或九宫格素材；清单记录不等于视觉合格。 |
| `kind: "text"` | 放到所属组的 `text` 子组，普通文案命名 `Txt…=Text`，实际输入用 `UInput…=Text` 并在导入蓝图指定值或提示。填 `text`、`x`、`y`、`size`、`color: "#RRGGBB"`。可选 `box: [宽,高]` 时 `x/y` 是文字框左上角；没有 `box` 时 `y` 是点文字基线。支持 `tracking`（千分之一 em）和 `leading`（pt），回读核对。 |
| 字体 | 可填 `font` 的 **PostScript 名**。省略时含汉字用 `MicrosoftYaHei`，其他用 `ArialMT`；粗体请显式指定字体。引擎报告找不到字体或 PSD 回读到的字体名不符时拒绝出包。仍需人工检查字形覆盖。 |
| `visible`、`previewOnly` | `visible: false` 控制 PSD 显隐。`previewOnly: true` 将图层保留在 PSD 并排除于本次建稿的 Unity 导出。后续通过 `export` 重新导出时，可通过 `--exclude '父组/原始层名'` 继续排除这些图层。 |

`--asset-root` 省略时，每份布局使用自己的所在目录。仙剑严格档将布局与授权原素材放在当次工作目录下；不要把客户端工程、外盘或网络当作自动补图来源。工具不扫描 Unity 项目，不自动选择同名美术。

## 出包与兼容范围

- 每稿输出 `<稿名>/<稿名>.psd`、`<稿名>.psd-structure.json`、有切图时的 `<稿名>.psd-assets/`、有文字时的 `<稿名>.psd-fonts.txt`，以及 `export-manifest.json`。`build` 另输出 `<稿名>.png`，替代 `0.1.0` 的 `.preview.png`。生成 PSD 的内容层补到全画布，回读核对 RGBA、原生文字块、层序、内嵌合成图和 `480×270` JPEG 缩略图。按实际画幅等比居中补白，回执 `details.writer.canvas` 记录建稿尺寸。`export` 保留原稿字节，不会把不符合制作规范的旧 PSD 改成合规稿。重编辑并另存后请检查最终 PSD，不能沿用旧回执。
- 普通 `=PNG`、简单图组、单样式 `=Text`、`=Button` 及 `anchor/pivot` 可导出。仅 PNG/JPG 切图的最终路径段去一个大小写敏感的 `Img`，节点名、上层目录、`c_` 和 `Array` 不改。`=JPG` 使用白底以及近似质量映射，不保证与 Photoshop 相同。
- 涉及底图的 Photoshop 混合层会对比前后两次渲染，生成独立的叠加切图。两次都完全透明的位置写为 RGBA(0,0,0,0)，避免不可见的随机颜色影响文件哈希和查重。
- 普通混合、无图层效果的像素层支持填充不透明度（`iOpa`）和普通像素蒙版。导出先按像素 Alpha、图层和填充不透明度、蒙版覆盖率计算透明度，再按可见范围裁切。普通像素蒙版支持密度、启用状态和边界外默认值，PSD 保留原始设置。
- 两个项目档默认导出可见且有 `=PNG` 等导出标记的参考层。旧参数 `--include-references`（`-IncludeReferences`）仍可使用。仅用于预览的图层可用 `--exclude`（`-Exclude`）按完整层路径排除，每个路径都要在**每份** PSD 唯一匹配。终端和回执会列出跳过的可见参考层。切图文件按规则编号，节点字段名保留。
- 从 0.1.9 起，项目安全档和改名 JSX 兼容档支持保留按钮源图名。状态组只有一张可见的、带 `=PNG` 标记的图片层时，按普通切图规则生成文件名。例如 `BtnClose=Button → Normal → c_close=PNG` 导出 `BtnClose/normal/c_close.png`，JSON 节点仍为 `BtnClose`。`options.buttonStates` 保留原状态表，`options.buttonStatePaths` 记录各状态在切图目录下的完整相对路径，含 `.png`。直接状态像素层、多图合成状态和原版 `digest-jsxbin` 兼容档沿用 `BtnClose--normal.png` 等路径。项目安全档仍支持有可见像素的单层 `=Button`，状态边界不一致时按绝对坐标补到同一框。
- 就地更新旧包时，同一按钮状态的 PNG 字节相同且目标没有已有资源冲突，Headless 会随文件迁移已有的 Unity `.meta`。更新新包应使用支持 `buttonStatePaths` 的 Unity 编辑器导入器。
- 切图坐标以 PSD 左上角为原点。项目安全档在需要适配旧导入器时向 JSON 增加 `PsdCanvas` 组。可用 `--keep-root` 或 `-KeepRoot` 保留原根层级。`project-complete` 在根节点标记 `psdCoordinates`，供新版导入器按原坐标摆放顶层及嵌套节点。列表有独立 `Widget…Item` 或旧式 `Item1`、`Template` 时，导入器可用其生成列表项。如果 `Viewport/Content` 内的独立 `Widget…Item` 和参考图能确定规则间距，结构会写入 `options.scrollLayout`，包含滚动方向 `direction`、列数 `columns` 及横纵步长 `stepX`、`stepY`（PSD 像素）。只有合层截图的稿件可静态导入，动态列表需要独立模板。
- `export` 读取 RGB/8 PSD v1。离线切图遇到不支持的渲染特性时会报告图层路径。画板、PSB 及不符合读取限制的文档需要先保存为受支持的 PSD。工具校验图像资源结构、合成图通道和实际使用的切图通道。离线切图保留原始 RGB 数值。文件上限 768 MiB，解码矩形最长边 8192 且不超过 16777216 像素，内嵌合成图解压上限 256 MiB（导出校验按流检查），单稿导出像素预算 512 Mi 像素。`build` 单稿上限 256 个布局节点。

## Unity 验收

指定 `Digest.resource-names.jsx` 用到 Photoshop DOM/Action Manager，不能脱离 PS 执行。Headless 回执标记 `exporter: headless`。用支持 `buttonStatePaths` 的 `Dragon/Psd 2 Unity Pro` 在隔离的工程副本和导出包副本中试导 JSON 和 Assets Folder。新版导入器把普通切图及按钮状态导入为 `Sprite (2D and UI) / Single`，并按结构里的路径绑定。检查层级、坐标、按钮 Sprite、项目 TMP 字体和 Mat、字段绑定及 `c_` 公共图命中。纯文字包没有切图时，Unity 的 Assets Folder 可留空。

在 Photoshop 批处理 JSX 中，调用 `$.evalFile` 前将 `$.global.PSD2UI_NON_INTERACTIVE` 设为 `true`，在 `finally` 中恢复原值。菜单直接运行时仍显示交互提示。

两档分别以实际 Photoshop 导出包为基准。铁匠铺、联盟列表、神兽排行榜和 `DigestEdge` 的 PSD、结构 JSON 与字体清单逐字节一致。铁匠铺 59 张、神兽排行榜 36 张、`DigestEdge` 1 张切图通过 RGBA 对照。联盟列表 20 张切图中有 19 张通过，另一张在 9,924 个全透明像素的 RGB 值上有差异。严格 `verify` 会检出这项差异，`--bytes` 也会检出 Photoshop PNG 的编码或元数据差异。

Unity `2021.3.45f1c1` 隔离工程通过示例建稿导入，覆盖层级、坐标、切图、按钮和文字数据。神兽 Prefab 用改名档的新导出包通过复验，覆盖 36 个 Sprite 绑定、39 个文字节点和字体材质、5 个按钮、参考层及渲染顺序。该验收使用隔离副本。

## 开发验证

`cargo test --locked --release` 可跑独立夹具。使用 `cargo test --locked --release -- --include-ignored` 启用真实回读与像素比对，需要设置以下环境变量。

- `PSD2UI_TEST_PHOTOCRAFT` 指向 PhotoCraft CLI 的 EXE。系统需安装微软雅黑和 Arial。
- `PSD2UI_TEST_HISTORICAL_PSD` 指向铁匠铺历史 `project-safe` 导出包中的 PSD。测试会按历史设置排除 `PanelBlacksmith/RtWorkshop/Reference1=PNG`，对照同级的结构和切图。
- `PSD2UI_TEST_DIGEST_PSD` 指向同一份铁匠铺 PSD 在 Photoshop 原版 Digest 导出包中的副本，结构、切图和字体清单需与 PSD 同级。

可用 `cargo run --release --example demo_assets -- <新素材目录>` 重建合成素材。

# tinyimage

把 PNG / JPG / JPEG 图片压缩到指定体积的 Windows 小工具，提供高（约 2–5 MB）、中（约 200 KB–2 MB）、低（<200 KB）三档压缩模式。原生 Win32 界面，单文件 exe，不需要安装运行库。

![界面截图](docs/screenshot.png)

## 使用

1. 双击 `tinyimage.exe`，把一张或多张 `.png` / `.jpg` / `.jpeg` 拖进窗口；或点击「选择图片…」多选文件。
2. 程序在后台依次压缩，窗口不会卡住；处理中显示当前进度，完成后显示每张图片的压缩结果汇总。
3. 原图改名为 `名字_0.扩展名`，压缩结果沿用原文件名。例如：
   - `photo.jpg` → `photo_0.jpg`（原图） + `photo.jpg`（压缩结果）
   - 如果 `photo_0.jpg` 已存在，会自动使用 `photo_0_0.jpg`、`photo_0_0_0.jpg`……
4. 原图本来就在所选模式的目标范围内时，程序不会修改任何文件，只提示「无需压缩」。
5. 点击「打开所在文件夹」可以在资源管理器中定位结果。

也可以把图片直接拖到 `tinyimage.exe` 图标上，或从命令行启动：

```powershell
.\tinyimage.exe "D:\Photos\photo.jpg"
```

支持一次拖入或选择多张图片，程序会按顺序逐张压缩，最后汇总成功、无需压缩和失败的数量。支持的扩展名只有 `.png`、`.jpg`、`.jpeg`。

适用于 64 位 Windows 10 / 11。exe 没有代码签名，首次运行时 Windows 可能提示「未知发布者」，选择「更多信息」→「仍要运行」即可。

## 压缩规则

- 三档压缩模式：高（约 2–5 MB）、中（约 200 KB–2 MB）、低（<200 KB）。结果通常落在所选区间的上沿附近。
- 优先保留清晰度：先尝试较大的尺寸和较高的 JPEG 质量，放不下时再逐级缩小。
- JPG 仍然输出 JPG；PNG 仍然输出 PNG，透明通道会保留，不会转成 WebP。
- PNG 使用索引调色板（最多 256 色）和 `tRNS` 透明信息来控制体积；缩放前会预乘 alpha，避免透明边缘出现黑边。
- 输出会去掉 EXIF / ICC 等元数据；手机照片的拍摄方向会先纠正，再输出。

## 构建

需要 Rust MSVC 工具链（Windows）和 Windows SDK 的 `rc.exe`：

```powershell
cargo build --release
copy target\release\tinyimage.exe .\tinyimage.exe
```

`.cargo/config.toml` 为 `x86_64-pc-windows-msvc` 启用 `+crt-static`，以减少目标电脑缺少
VC++ Redistributable 的风险。

生成的是独立 exe，只依赖 Windows 自带的系统 DLL。项目里的 `tinyimage.manifest` 用于启用 Per-Monitor V2 DPI 感知和现代文件选择框。`app.rc` 把 `assets/tinyimage.ico` 和版本信息嵌入 exe；窗口启动时也从同一个图标资源加载大/小图标，因此标题栏、任务栏和资源管理器里的图标保持一致。修改图标后可用 `powershell -ExecutionPolicy Bypass -File tools\make_icon.ps1` 重新生成 `.ico`。如果找不到 `rc.exe`，构建仍会继续，但 exe 不会带自定义图标。

想调整各档体积区间，可修改 `src/compress.rs` 里 `CompressionMode` 的 `accept_low` / `accept_high`，然后重新构建。

运行测试：

```powershell
cargo test --release
```

## 项目结构

```text
src/main.rs         程序入口（隐藏控制台）
src/gui.rs          原生 Win32 自绘界面、拖放、文件选择、后台任务
src/compress.rs     JPEG / PNG 压缩、备份、安全写入
tinyimage.manifest  Windows 清单
app.rc              图标和版本信息资源
assets/tinyimage.ico  多尺寸应用图标
tools/make_icon.ps1   从矢量图形重新生成 .ico
build.rs            用 rc.exe 嵌入资源，并链接 Windows 清单
```

## 已知限制

- 仅支持 Windows。
- 不支持文件夹递归、WebP、GIF、BMP 等。
- 噪点很多或细节极密的图片，为了达到目标体积会明显缩小分辨率。
- JPEG 使用 4:2:0 色度抽样和渐进式编码，适合照片；对极锐利的文字截图不如 PNG 合适。

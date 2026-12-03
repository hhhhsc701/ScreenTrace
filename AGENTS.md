# ScreenTrace 开发约定

本文件适用于整个 ScreenTrace 项目。修改前阅读相关源码、`Cargo.toml`、`Cargo.lock` 和现有构建配置。改动应通过功能的正常入口生效，优先复用已有模块，并兼容已有数据库、交换文件和安装版本产生的数据。

## 技术栈

- 应用通过 `rustup` 使用稳定版工具链，采用 Rust 2024 版次。界面使用 CPUI `0.1.1`，复用其列表、日期范围选择器和原生文件对话框。`vendor/cpui` 保留对固定版本的本地补丁，维护窗口关闭后继续驻留、事件循环唤醒和重新打开窗口所需的改动。
- 菜单栏和系统托盘使用 `tray-icon`，提供打开主窗口、暂停、恢复和退出。截图、OCR、SQLite 和网络工作在后台执行，由事件循环通知 CPUI 刷新。
- 本机持久化使用 `rusqlite` 和内置 SQLite。应用数据路径用 `directories` 定位，日期和时区用 `chrono`、`chrono-tz`、`iana-time-zone` 处理。`serde` 和 `serde_json` 负责序列化，`uuid` 负责标识，`tempfile` 用于原子导出，`sha2` 用于归档缓存键，`anyhow` 用于错误上下文。
- 模型请求使用 `reqwest` 的阻塞客户端和 Rustls，在后台执行。API 密钥通过 `keyring` 保存到 macOS 钥匙串或 Windows 凭据管理器。数据库、交换文件和日志只使用完成任务所需的数据字段，密钥由系统凭据服务管理。

## 平台与屏幕识别

- macOS 支持 14 及以上的 Apple Silicon。通过 `objc2` 系列绑定和 `block2` 调用 AppKit、Core Graphics、ScreenCaptureKit 和 Vision。按可见窗口的前后顺序选择前台应用的内容窗口，跳过透明窗口和无标题的工具栏。根据 ScreenCaptureKit 返回的授权错误显示录屏权限状态，设置页保留系统授权入口。用 Vision 识别简体中文和英文。
- Windows 支持 Windows 11 x64。通过 `windows` 和 `windows-future` 调用 Windows Graphics Capture、Direct3D 11 和 `Windows.Media.Ocr`。复用采集线程内的系统识别器，使用 Windows 已安装的简体中文和英语 OCR 语言功能。双语结果按画面位置归并，输入尺寸遵守 `OcrEngine::MaxImageDimension`。
- Windows 无边框截图使用 MSIX 的 `graphicsCaptureWithoutBorder` 能力。由用户在设置中发起 Windows 授权，采集线程查询当前权限，通过后在启动截图会话前关闭边框。授权不可用时继续使用系统边框。 [微软无边框截图说明](https://learn.microsoft.com/windows/uwp/api/windows.graphics.capture.graphicscapturesession.isborderrequired)
- Windows 桌面版通过 MSIX 获得 `Windows.Media.Ocr` 所需的包身份。保留 `packaging/msix/AppxManifest.xml` 中对 `%LOCALAPPDATA%\ScreenTrace\ScreenTrace\data` 的虚拟化排除，以沿用旧版的活动库和配置。Windows `0.1.0` 使用过 NSIS 和 Tesseract，`0.1.1` 起以 MSIX 和系统 OCR 为准。 [微软 WinRT 桌面 API 说明](https://learn.microsoft.com/windows/apps/desktop/modernize/desktop-to-uwp-supported-api#apis-that-require-package-identity)

## 采集、存档与总结

- 初次启动由用户开启记录。默认每 30 秒采样一次前台窗口。采集间隔可在设置中按整数秒调整，保存后从上次采集开始的时间重新计算下次采集。暂停、锁屏、休眠、连续 5 分钟无操作或当前应用被排除时，跳过采集。截图只在内存中用于 OCR，处理后释放。遇到权限、窗口可用性或 OCR 问题时，保留可读取的应用和窗口信息并显示状态。
- 活动时间以 UTC 保存，用首次启动时的系统时区筛选和生成报告。日期范围包含起止两天，查询按起始日期的本地午夜到结束日期次日的本地午夜处理。每条活动默认保存最多 16,000 个识别字符，记录长期保留并由用户按日期或设备删除。删除活动时同步清理引用它的归档和总结。
- 跨设备交换使用带版本号的 JSONL。按所选日期导出当前设备的活动，导入时保留原始设备标识，按设备和活动标识去重。文件校验失败时撤销整次导入。修改字段或存储结构时检查旧数据库和既有交换文件能否继续读取。
- 生成总结时才调用用户配置的 HTTPS OpenAI 兼容 `POST /chat/completions`。发送前应用排除规则，正文使用活动时间、应用名、窗口标题、限长 OCR 摘录和来源引用所需的编号。每条摘录最多 600 个字符，手动生成前可预览并剔除条目。
- 定时日报由用户启用，默认 18:00，只使用当前设备记录。重启或唤醒后补做启用期间有活动的漏跑日期。手动总结支持选择日期和多个已导入设备。总结默认使用简体中文，以活动为依据并保留来源引用。输入一致时复用日归档，生成失败时保留上次成功结果，支持复制和导出 Markdown。

## 构建与验收工具

- 搜索项目文件和源码优先使用 `rg --files` 与 `rg`，小范围修改使用 `apply_patch`。使用 `Cargo.lock` 复现依赖，有意修改依赖时同步更新锁文件。按受影响的功能选择构建和检查命令。

  ```sh
  cargo fmt --all -- --check
  cargo test --locked
  cargo clippy --locked --all-targets -- -D warnings
  ```

- macOS 使用 Xcode Command Line Tools 和 CI 中配置的 `cargo-packager 0.11.8`。运行 `bash ./packaging/build-macos.sh`，以 `MACOSX_DEPLOYMENT_TARGET=14.0` 构建 DMG，产物放入 `dist`。本地测试版对整个 `.app` 使用 ad hoc 签名。脚本解包 PKG 并运行 `codesign --verify --deep --strict` 校验包内应用。可用 `hdiutil verify` 核对磁盘镜像，用 `plutil` 核对应用元数据。本地安装在 `.tooling/rust` 下的 Rust 工具链可按 `README.md` 加载。
- Windows 原生构建使用 `x86_64-pc-windows-msvc`、Visual Studio C++ Build Tools、Windows SDK、PowerShell 7 和 NSIS 3.13。运行 `./packaging/build-windows.ps1`，脚本测试、编译并通过 `MakeAppx.exe` 在临时目录生成 MSIX，嵌入 NSIS 安装程序后清理。`dist` 和 CI 只交付 `-setup.exe`。安装程序用系统自带的 Windows PowerShell 注册内嵌的 MSIX。Windows 发布版本同时核对 Cargo 和 MSIX 清单。
- 在 Mac 上验证 Windows 目标时可用 `cargo xwin build`、`cargo xwin clippy`、Clang 和 LLD。可以用 Microsoft MSIX SDK 的 `makemsix pack` 打包测试版，再用 `makemsix unpack -ss` 验证。MSIX 也可用 `unzip -t` 和 Python `zipfile` 检查 x64 可执行文件、包清单和 `AppxBlockMap.xml`。安装、包身份、系统语言功能、实际采集及升级后读取旧库需要 Windows 11 实机验收。跨平台打包入口见 `.github/workflows/build.yml`。
- OCR 回归测试优先使用 CPUI `Offscreen` 生成的合成图，HTTP 测试使用本地模拟接口。macOS OCR 性能可用 Swift 调用 Vision，配合 `/usr/bin/time -l` 测量合成图。报告数据时注明平台、图片尺寸和测试范围。检查窗口驻留与重新打开时可用原生事件循环测试或 Codex 的 `cua_repl`。交付时如实写明已执行的测试和待验收项。

## 表达规范

- 问答、代码注释和文档用清楚自然的表达，保留必要且完整的技术术语。用具体行为、条件、原因和结果说明问题，避免生硬直译、自造词和会造成歧义的缩略语。
- 除非用户明确要求逐字引用，全文避免 Unicode `U+201C` 和 `U+201D`。缩写直接使用标准写法。普通判断优先用肯定句表达，有明确对比需求时再作对比。

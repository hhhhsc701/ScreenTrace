# ScreenTrace

ScreenTrace 用 Rust 和 CPUI 在本机记录前台应用、窗口标题和识别文字。可以查看活动时间线，生成日报或自定义日期范围内的工作总结，并复制或导出 Markdown。

## 使用

1. 点击开始记录。macOS 在设置页请求屏幕录制权限。截图在内存中识别，随后释放。
2. 在设置页填入 HTTPS 兼容接口地址、模型和 API 密钥。兼容接口地址可填到 `/v1`，应用会拼接 `/chat/completions`。
3. 切到总结，选择日期和设备。预览活动后可以取消勾选个别条目，再点击生成总结。
4. 如需定时日报，在设置页确认自动发送范围后保存。默认每天 18:00 使用当前设备的活动，退出应用期间错过的日报会在再次运行时补做。
5. 如需合并设备，在一端导出本机日期范围内的 JSONL 文件，在另一端导入，然后在手动总结里同时勾选设备。活动时间按设置页显示的时区筛选。

在设置 → 采集与应用排除中，填写以秒为单位的采集间隔并点击 **保存采集间隔**。默认 30 秒，保存后按新间隔安排下一次采集。

macOS 更新后，如已开启授权但仍提示打开屏幕录制设置，先从菜单栏退出 ScreenTrace。在系统设置 → 隐私与安全性 → 屏幕与系统音频录制中移除旧的 ScreenTrace 条目，用 `+` 重新添加应用程序目录里的新版并打开开关。重新打开 ScreenTrace，切到要记录的窗口，等一个采集间隔后查看新记录。

更新时运行新版安装程序即可。安装程序会关闭正在运行的 ScreenTrace，安装完成后重新打开。记录会按原来的设置继续，更新期间会短暂停止采集。

关闭主窗口后记录会继续。菜单栏或系统托盘可以打开主窗口、暂停记录或退出。设置页可登记排除应用，活动页可按日期或设备删除记录。API 密钥由 macOS 钥匙串或 Windows 凭据管理器保存。

Windows 使用系统的 `Windows.Media.Ocr`。在 Windows 设置的时间和语言 → 语言和区域中，打开简体中文或英语的语言选项，安装光学字符识别功能。两种语言都可用时，应用合并同一窗口中的中英文识别结果。

Windows 安装完成后，在 ScreenTrace 的设置 → 采集与应用排除中点 **授权无边框截图**，并在 Windows 弹窗中允许。之后定时截图可以关闭黄色边框。可以通过同一区域的按钮打开 Windows 截图边框设置，修改授权。

## 构建

### macOS 14+ Apple Silicon

准备 Rust 稳定工具链和 Xcode Command Line Tools。项目内安装过 Rust 时，可以先加载该工具链。

```sh
export CARGO_HOME="$PWD/.tooling/rust/cargo" RUSTUP_HOME="$PWD/.tooling/rust/rustup"
export PATH="$CARGO_HOME/bin:$PWD/.tooling/bin:$PATH"
```

安装、测试和打包。

```sh
export MACOSX_DEPLOYMENT_TARGET=14.0
cargo test --locked
cargo install cargo-packager --version 0.11.8 --locked
bash ./packaging/build-macos.sh
```

打开 `dist` 中的 DMG，运行里面的 `ScreenTrace.pkg`，将应用安装或更新到 `/Applications/ScreenTrace.app`。

分发签名版本时，用 `MACOS_HELPER_SIGNING_IDENTITY` 指定签署安装辅助程序的 Developer ID Application 证书，用 `MACOS_INSTALLER_SIGNING_IDENTITY` 指定签署 PKG 的 Developer ID Installer 证书。应用本体的签名仍通过 `cargo-packager` 配置。

### Windows 11 x64

准备 Rust 的 `x86_64-pc-windows-msvc` 工具链、Visual Studio C++ Build Tools、Windows SDK、PowerShell 7 和 NSIS 3.13。

```powershell
./packaging/build-windows.ps1
```

脚本运行测试，并将 Windows 安装程序 `-setup.exe` 放入 `dist`。构建时用 MakeAppx 临时生成 MSIX，由 NSIS 嵌入 EXE 后清理。内嵌的 MSIX 为 Windows.Media.Ocr 和无边框截图授权提供包身份。

在 Windows 11 x64 上用管理员账户双击 `screentrace_0.0.1_x64-setup.exe`，确认系统的管理员提示。首次安装后，从开始菜单打开 **ScreenTrace**。应用继续使用原来的本机数据目录。卸载入口在 Windows 设置 → 应用 → 安装的应用。

正式分发时，将清单的 `Publisher` 改为受信任签名证书的主题，在嵌入前用该证书给 MSIX 签名。 [微软安装说明](https://learn.microsoft.com/windows/msix/package/unsigned-package)

## 发布 GitHub Release

选择包含发布工作流的提交，为该提交创建版本标签。在 GitHub 的 Releases 页面选择这个标签，点击 **Publish release**。正式版和预发布版都会触发构建。两端都成功后，macOS Apple Silicon 的 `.dmg` 和 Windows x64 的 `-setup.exe` 会出现在这次 Release 的 **Assets** 中。

仓库需要允许在发布后添加附件。可在 **Actions** 查看构建进度。上传中断时，重新运行失败的作业即可补齐缺少的安装包，已有的同名附件会保留。

## 实机检查

在编辑器分别展示中英文，开始记录并切回编辑器。等一个采集间隔后在时间线核对应用、窗口和文字。检查锁屏、暂停、应用排除、关闭窗口后继续记录，以及从托盘重新打开。使用真实接口前先查看发送预览。两端分别试导出和导入同一份活动，并在手动总结中选择两个来源。

面向外部分发时，可在打包环境配置开发者签名和 macOS 公证。 [CPUI 打包指南](https://cpui.io/zh-cn/guides/distribution/)

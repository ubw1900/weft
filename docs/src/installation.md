# 安装与更新

从 [Weft 正式版](https://github.com/ubw1900/weft/releases/latest) 下载适合系统和处理器的安装包。`x86_64` 对应 Intel 或 AMD 的 x64 系统，`aarch64` 对应 ARM64，包括 Apple Silicon。不要从其他项目的发布页下载 Weft 更新。

- **Windows**：使用 `.exe` 安装器。当前版本未做代码签名，系统可能提示未知发布者。请先确认下载来源。
- **macOS**：打开 `.dmg`，把 Weft 拖到可写的 `/Applications` 或 `~/Applications`，再启动应用。不要直接在磁盘映像内使用。未公证版本可能被系统拦截。
- **Linux**：在源码根目录执行 `sh script/install.sh`，或将 `.tar.gz` 内的 `weft.app` 解压到 `~/.local`，运行 `~/.local/weft.app/bin/weft`。

独立安装的正式版默认检查 GitHub 上的最新完整版本。下载后，Weft 会核对 GitHub 提供的 SHA-256 摘要，并请你确认是否退出并安装。摘要不能替代发布者签名。请勿在应用包内存放个人文件，更新会替换应用包。通过包管理器安装时，请用相应的包管理器升级。

可从「Weft → 检查更新…」手动检查。如果没有此菜单，请先从发布页手动安装带更新器的版本。要关闭自动更新，请参考[设置与扩展](configuration.md)。

> [!IMPORTANT]
> Remove this line to confirm you've reviewed this PR before submitting.

# Weft

Weft 是基于 [Zed](https://github.com/zed-industries/zed) 的独立代码编辑器项目，并非 Zed 官方发行版。这个版本精简了部分上游功能，调整了应用名称和资源，并提供独立的跨平台打包流程。

[下载正式版](https://github.com/ubw1900/weft/releases/latest) · [使用指南](docs/src/SUMMARY.md) · [数据说明](legal/privacy-policy.md) · [反馈问题](https://github.com/ubw1900/weft/issues) · [参与贡献](CONTRIBUTING.md)

## 构建安装包

有仓库写入权限的用户可以在 [Build Weft](https://github.com/ubw1900/weft/actions/workflows/build.yml) 中点击 **Run workflow**，勾选一个或多个平台。默认不发布，构建成功后在运行详情页的 **Artifacts** 中下载对应安装包，保留期为 7 天。如需同时发布，勾选 **Publish to GitHub Releases**，详见下方发布说明。

在项目根目录本地打包时，使用 [rust-toolchain.toml](rust-toolchain.toml) 指定的 Rust 工具链。各平台的依赖准备步骤见[构建工作流](.github/workflows/build.yml)。

| 平台 | 打包命令 | 输出格式 |
| --- | --- | --- |
| Windows x64 / ARM64 | 在对应架构的主机上使用 PowerShell 7.3+ 和 Inno Setup 6，运行 `build.bat installer` | `.exe` |
| macOS Intel / Apple Silicon | 使用 macOS 26 或更新的 SDK，运行 `script/bundle-mac`（默认主机架构） | `.dmg` |
| Linux x64 / ARM64 | 在对应架构的主机上运行 `mkdir -p target/release && script/bundle-linux --skip-sentry` | `.tar.gz` |

## 安装和自动更新

首次使用请从 [ubw1900/weft 的最新正式发行版](https://github.com/ubw1900/weft/releases/latest) 下载对应的安装包。旧版如果没有「检查更新」菜单，需要先手动安装一次包含更新器的版本。

| 系统 | x64 / Intel | ARM64 / Apple Silicon | 支持应用内更新的安装位置 |
| --- | --- | --- | --- |
| Windows | `Weft-x86_64.exe` | `Weft-aarch64.exe` | 使用安装程序安装 |
| macOS | `Weft-x86_64.dmg` | `Weft-aarch64.dmg` | 可写的 `/Applications/Weft.app` 或 `~/Applications/Weft.app`，不要直接从 DMG 运行 |
| Linux | `Weft-x86_64.tar.gz` | `Weft-aarch64.tar.gz` | 将 `weft.app` 解压至 `~/.local/weft.app`，运行 `~/.local/weft.app/bin/weft` |

Linux 也可在项目根目录执行 `sh script/install.sh` 首次安装并创建桌面快捷方式。不要把个人文件放在应用包内，更新会整体替换该目录。由包管理器安装的版本请使用对应包管理器更新。

独立安装的正式版启动约 15 秒后检查一次更新，之后每 4 小时检查一次。应用按当前二进制架构选择安装包，下载并校验 GitHub 提供的 SHA-256 摘要后，询问是否退出并安装。取消后可以通过「Weft → 检查更新…」重新发起更新。可在常规设置中关闭「自动更新 Weft」，或在用户设置中设置 `"auto_update": false`，不影响手动检查。

## 发布正式版

发布仅限 `ubw1900/weft`。确保仓库已启用 GitHub Actions，允许发布任务写入仓库内容，且 `crates/zed/RELEASE_CHANNEL` 为 `stable`。发布新版本前，将 `crates/zed/Cargo.toml` 的 `version` 更新为更高的 `X.Y.Z`，同步 `Cargo.lock` 中 `zed` 包的版本，提交并推送。

首次发布前，在 GitHub 的 Settings → Environments 中创建 `macos-signing` 和 `release`，只允许受保护的 `main` 分支和正式版标签 `v*.*.*` 部署，并设置审核人。另用 Rulesets 限制正式版标签的创建、修改和删除。工作流引用环境名称并不会自动启用保护。先手动选齐六个平台且**不勾选发布**，核实各平台安装、启动和更新检查；此时不会使用发布凭据。正式发布前请核对标签所指提交、版本及源码完整性。

在 [Build Weft](https://github.com/ubw1900/weft/actions/workflows/build.yml) 中任选一种方式发布：

- **手动发布**：点击 **Run workflow**，选择要发布的分支，勾选目标平台和 **Publish to GitHub Releases** 后运行。所选平台全部构建成功后，工作流在本次构建的提交上创建 `vX.Y.Z` 标签和 Release，自动生成发布说明并上传安装包。无需提前创建标签。
- **标签发布**：推送与项目版本一致的标签（如 `v1.33.0`），自动构建并发布 Windows、macOS、Linux 各自的 x64 和 ARM64 安装包。普通分支推送不会触发发布。

同一版本可以分批发布。补发时选择原标签或指向同一提交的分支，只会添加或替换本次勾选的安装包，并刷新发布说明中的下载表格。其他平台的文件和表格外的说明保持不变。标签指向不同提交时发布会停止；代码变更后请升级版本。

补发时建议只勾选缺少的平台。替换同名安装包时，GitHub CLI 会先删除旧文件再上传新文件，上传失败需重新运行。启用了不可变发行版的仓库请一次选齐六个平台，发布后无法补传或替换。

客户端只检查 **Latest**。部分平台的安装包会出现在 Releases 中，但工作流不会将其设为 Latest。六个安装包齐全且版本高于当前 Latest（或尚无 Latest）时，工作流会自动将该版本设为 Latest。

Windows 安装包未签名，可能出现未知发布者提示。macOS 默认使用临时签名，未经 Apple 公证，可能被 Gatekeeper 拦截。要使用 Developer ID，请仅在 `macos-signing` 环境的 Secrets 中配置 `MACOS_SIGNING_IDENTITY`（Developer ID Application 身份）、`MACOS_CERTIFICATE`（Base64 编码的 P12）、`MACOS_CERTIFICATE_PASSWORD`、`APPLE_NOTARIZATION_KEY`（P8 密钥文本）、`APPLE_NOTARIZATION_KEY_ID` 和 `APPLE_NOTARIZATION_ISSUER_ID`。只填写部分凭据会中止签名。迁移后删除仓库级同名凭据。正式发布时，构建任务先生成未签名的中间包，签名任务单独处理该包；不要分发 `unsigned-*` 中间产物。发布任务使用 `release` 环境和本次运行的临时令牌，不需要个人访问令牌。

SHA-256 校验用于确认安装包与 GitHub 上的文件一致，不能替代发布者签名。请限制仓库的标签推送和发行版权限。

### 编写发布说明

沿用 [Zed 的 Release Notes 规范](https://zed.dev/docs/development/release-notes)。直接提交时，在 Git 提交正文末尾写 `Release Notes:`，空一行后列出用户能感知的变化。走 PR 时，在 PR 正文填写，并在合并或压缩合并时将该段保留在最终提交正文中。提交标题不需要 `feat:` 等前缀。

```text
Release Notes:

- Added 支持在编辑器中打开终端输出。
- Improved 优化了大型文件的滚动体验。
- Fixed 修复了恢复工作区后编辑器无法输入的问题。
```

只写适用的条目。纯内部修改写 `- N/A`。`[GPUI]` 前缀的条目只面向 GPUI 使用者，不进入 Weft 的说明。工作流按 `Added`、`Improved`、`Fixed` 分组去重，其他条目放入「其他变化」。说明原文不翻译，请直接用中文描述。

新建 Release 时，工作流从版本号低于当前版本的最高正式 Release 开始，沿当前提交的第一父链读取提交正文。首次发布只取最近 20 条，避免引入全部上游历史。合并 Zed 上游时，请在合并提交中只记录 Weft 实际保留的变化。缺少 `Release Notes:` 的提交不会发布标题；没有有效条目时仅提示未记录变更并附上历史链接。

补发只更新下载表格，不重新生成说明。手动编辑时请保留 `<!-- weft-downloads:start -->` 和 `<!-- weft-downloads:end -->`，将自定义内容放在这两个标记之外。

## 项目来源与许可

上游代码的版权归 Zed Industries 及相应贡献者所有。Weft 主程序采用 [GPL-3.0-or-later](LICENSE-GPL) 许可。部分组件采用 [Apache-2.0](LICENSE-APACHE) 或其他许可，请参阅对应目录中的许可证和第三方声明。每个正式版对应发布页上同名标签的源码；下载该版本的 Source code 即可获取本仓库的源码及构建脚本。连接外部服务前请查阅[第三方服务条款](legal/third-party-terms.md)。

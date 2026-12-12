> [!IMPORTANT]
> Remove this line to confirm you've reviewed this PR before submitting.

# Weft

Weft 是基于 [Zed](https://github.com/zed-industries/zed) 的独立代码编辑器项目，并非 Zed 官方发行版。这个版本精简了部分上游功能，调整了应用名称和资源，并提供独立的跨平台打包流程。

## 构建安装包

有仓库写入权限的用户可以在 [Build Weft](https://github.com/ubw1900/weft/actions/workflows/build.yml) 中点击 **Run workflow**，勾选一个或多个平台。构建成功后，在运行详情页的 **Artifacts** 中下载对应安装包，保留期为 7 天。

在项目根目录本地打包时，使用 [rust-toolchain.toml](rust-toolchain.toml) 指定的 Rust 工具链。各平台的依赖准备步骤见[构建工作流](.github/workflows/build.yml)。

| 平台 | 打包命令 | 输出格式 |
| --- | --- | --- |
| Windows x64 / ARM64 | 在对应架构的主机上运行 `build.bat installer` | `.exe` |
| macOS ARM64 | `script/bundle-mac aarch64-apple-darwin` | `.dmg` |
| Linux x64 | `mkdir -p target/release && script/bundle-linux --skip-sentry` | `.tar.gz` |

## 项目来源与许可

上游代码的版权归 Zed Industries 及相应贡献者所有。Weft 主程序采用 [GPL-3.0-or-later](LICENSE-GPL) 许可。部分组件采用 [Apache-2.0](LICENSE-APACHE) 或其他许可，请参阅对应目录中的许可证和第三方声明。

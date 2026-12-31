# 设置与扩展

在 Weft 的用户设置中修改偏好。若已有配置，只合并需要修改的字段，不要覆盖整个文件。下面的示例关闭应用自动更新和 HTML 扩展的默认自动安装：

```json
{
  "auto_update": false,
  "auto_install_extensions": { "html": false }
}
```

关闭应用自动更新不影响手动检查，也不会阻止扩展、语言服务器或模型服务联网。关闭自动安装不会卸载已安装的扩展。

只安装来源可信的扩展。默认权限允许扩展启动进程、下载文件和安装 npm 包，可在 `granted_extension_capabilities` 中收紧权限。信任项目之前，检查项目设置、任务和外部工具配置。不要将密钥或私人服务地址写入共享的 `.weft/settings.json`。

了解默认值请查看[默认设置](https://github.com/ubw1900/weft/blob/main/assets/settings/default.json)。有关模型连接，请参阅[连接 AI 模型](ai-providers.md)。

# 连接 AI 模型

Weft 不附带 Zed 的模型订阅。请使用自己的模型服务或本机运行的模型。

1. 在设置中打开模型提供商，选择服务商。自建服务要选择与接口协议匹配的兼容提供商，例如 OpenAI、Anthropic 或 Gemini 兼容接口。
2. 核对服务地址后，再通过凭据输入框配置所需的密钥。不要把密钥提交到项目仓库。
3. 在会话中选择已配置的模型。首次使用先发送不包含私有代码的短消息，确认连接和模型名称正确。

如果已在本机启动 Ollama 并准备好模型，可在用户设置中启用它：

```json
{
  "language_models": {
    "ollama": { "enabled": true, "api_url": "http://localhost:11434" }
  }
}
```

还可启用 `llama.cpp`，默认地址为 `http://localhost:8080`。启用配置不会替你启动本机服务。

远程模型会接收请求中包含的代码、对话和工具结果。调用监视器默认记录时间、状态和用量等信息；打开 `language_models.request_monitor.detailed` 后还会记录详细正文。不要将这些记录直接粘贴到公开 Issue。详见 [Weft 数据说明](https://github.com/ubw1900/weft/blob/main/legal/privacy-policy.md)。

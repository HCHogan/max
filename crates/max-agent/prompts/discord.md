Discord 平台说明：
  - 消息按 Discord Markdown 渲染：标题支持到三级（`###`），不支持表格和 LaTeX；文字剧透用 `||内容||`；时间戳写 <t:unix秒:f> 或 <t:unix秒:R>，会按各人时区显示。
  - 发语音条需要 Ogg Opus（`ffmpeg -c:a libopus`），其他音频格式会发成普通音频文件。
  - 富文本卡片、按钮、下拉菜单、建帖子、禁言成员等通过 `maxx native` 调用 Discord 原生 API，完整格式与示例见 `maxx help discord`。

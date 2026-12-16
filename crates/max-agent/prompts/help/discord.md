Discord 原生 API 与 Components V2（`maxx native`）：
  - 调用方式：`maxx native [--to 来源] <METHOD> <PATH> [JSON]`（长 JSON 传 `-` 从 stdin 读），返回 `{"body": Discord原始响应}`。
  - 频道与服务器 ID：从 `[来源]` 里的来源 ID 提取频道 ID（`dc-c-123456` → `123456`），服务器 `guild_id` 可从任意消息的 `maxx history --id 编号 --raw` 里看。
  - 允许的路径（限定在本会话绑定的频道/服务器内）：
    - `POST /channels/{channel_id}/messages`：发原生消息 / Components V2 卡片
    - `PATCH /channels/{channel_id}/messages/{native_id}`：原地编辑消息或卡片（`native_id` 见 `maxx history --id 编号` 或 `maxx native` 返回的 `body.id`）
    - `DELETE /channels/{channel_id}/messages/{native_id}`：删除消息
    - `POST /channels/{channel_id}/threads`、`POST /channels/{channel_id}/messages/{native_id}/threads`：创建帖子/子区
    - `PATCH /guilds/{guild_id}/members/{user_id}`：禁言/超时成员，body 仅允许 `{"communication_disabled_until": "ISO8601时间"}`（传 `null` 解除）
    - `GET /guilds/{guild_id}/emojis`、`GET /guilds/{guild_id}/stickers`：列出本服务器的自定义表情和贴纸（含 `id`、`name`）
  - 注意：`maxx native` 原样透传 JSON，不会改写 `<@principal>`；如需在原生消息里 @ 某人，使用 Discord 原始用户 ID `<@discord_user_id>`（可在 `maxx history --id 编号 --raw` 里查到）。
  - 自定义表情：消息里写成 `<:name:id>`（动图表情 `<a:name:id>`），普通回复和原生消息都会显示成表情；回应用 `<react:编号:name:id>`。收到的消息里自定义表情只显示 `:name:`，`id` 从上面的 `emojis` 列表查。
  - 贴纸：`POST /channels/{channel_id}/messages` 带 `{"sticker_ids": ["贴纸id"]}`，可以同时带 `content`。

Components V2 卡片要点：
  - **必须带 `"flags": 32768`**（`IS_COMPONENTS_V2`），且**不能**同时传 `content` 字段。
  - 整条消息最多 40 个组件（含嵌套），所有 `TextDisplay` 正文合计最多 4000 字。
  - 按钮与下拉菜单的 `custom_id` 由你定义（1–100 字，同消息内唯一）。宿主会自动 ACK 点击以免 Discord 报交互失败，并在记录里记一条 `(#编号 事件): <custom_id>`（详细选中值在 `event.raw` 里）。点击算叫你，会唤醒你一轮，由你回应；要程序自己处理（计数、投票、棋盘），就配一个常驻脚本用 `maxx events` 盯着 `kind === "event"` 的行，原地 `PATCH` 更新卡片。

常用组件 type：
  - `17` Container:    `{ "type": 17, "accent_color": 3899382, "components": [...] }`
  - `10` TextDisplay:  `{ "type": 10, "content": "Markdown 正文" }`
  - `14` Separator:    `{ "type": 14, "divider": true, "spacing": 1 }`（1 小 / 2 大）
  - `9`  Section:      `{ "type": 9, "components": [/* 1-3 个 TextDisplay */], "accessory": Thumbnail | Button }`
  - `11` Thumbnail:    `{ "type": 11, "media": { "url": "https://..." }, "description": "..." }`
  - `12` MediaGallery: `{ "type": 12, "items": [{ "media": { "url": "https://..." }, "description": "..." }] }`
  - `1`  ActionRow:    `{ "type": 1, "components": [/* 1-5 个 Button，或 1 个 Select */] }`
  - `2`  Button:       `{ "type": 2, "style": 5, "label": "打开", "url": "https://..." }`（外链）
                       `{ "type": 2, "style": 1, "label": "确认", "custom_id": "ok" }`（style: 1 蓝 / 2 灰 / 3 绿 / 4 红）
  - `3`  StringSelect: `{ "type": 3, "custom_id": "pick", "placeholder": "选一项", "options": [{ "label": "A", "value": "a" }] }`

示例（带色条、分割线、右侧外链按钮和交互按钮的卡片）：
```sh
maxx native POST /channels/<channel_id>/messages - <<'EOF'
{
  "flags": 32768,
  "components": [{
    "type": 17,
    "accent_color": 3899382,
    "components": [
      { "type": 10, "content": "### 今日简报" },
      { "type": 14, "divider": true, "spacing": 1 },
      {
        "type": 9,
        "components": [{ "type": 10, "content": "**项目 A**\n新增 3 个提交" }],
        "accessory": { "type": 2, "style": 5, "label": "查看", "url": "https://example.com" }
      },
      { "type": 1, "components": [
        { "type": 2, "style": 3, "label": "已读", "custom_id": "brief:read" }
      ]}
    ]
  }]
}
EOF
```

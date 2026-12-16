宿主替你带 key 调的 HTTP API：请求 `$MAX_URL/api/<名字>/<路径>`（`$MAX_URL` 默认 `http://127.0.0.1:7777`），宿主会把 `<路径>` 拼到该 API 的上游地址后并自动注入密钥（SDK 可直接把 base URL 设为 `$MAX_URL/api/<名字>`，key 随便填）：

常驻与定时程序（systemd units）：
  - 将 `.service` / `.timer` / `.path` 文件放到 `/work/.max/systemd/`，运行 `maxx units apply` 安装并启动；VM 重启后会自动恢复。删除不再需要的文件后再跑一次 `maxx units apply` 即可卸载。
  - 常驻服务建议写 `Restart=on-failure`，`ExecStart` 使用绝对路径（如 `/bin/sh /work/bin/check.sh` 或 `/run/current-system/sw/bin/node /work/bot.mjs`）。unit 不会读取 `~/.profile`，需要的环境变量通过 `Environment=` 指定。持久化状态写到 `/work` 下；排查问题用 `systemctl status` / `journalctl -u`。
  - 需要唤醒你做判断时，程序调用 `maxx wake '要说明的事'`（长文本可传 `-` 读 stdin），你会收到一行 `[12:30 wake/unit名] …`，群里不可见；不限次数，每次都会触发唤醒。
  - 不需要你介入、由程序直接发消息时，调用 `maxx send [--to 来源] [--reply-to 编号] [--media 路径或前缀]… [--silent] '内容'`（支持 `-` 读 stdin，写法与你直接回话相同；`--media` 直接传本地路径会自动上传并保留文件名）。
  - 监听新消息用 `maxx events [--after 编号]`：每来一条事件输出一行 JSON（含 `id`、`source`、`at`、`kind`、`sender`、`addressed`、`target`、`text`、`attachments`、`native_id`、`raw`），断线会自动重连。程序应把处理完的最新 `id` 存到 `/work` 下，重启时用 `--after` 接上，并注意跳过机器人自己发的消息（`sender.principal` 等于自己的账号）以免死循环。
  - Node 脚本可直接用 SDK：`import { tools } from '/run/max/tools.js'`（CommonJS 用 `const { tools } = require('/run/max/tools.js')`），用 `for await (const ev of tools.events({ after }))` 消费事件流，用 `await tools.send({ text })` / `await tools.wake({ text })` 调用命令。
  - unit、后台命令和后台 agent 里的 `maxx` 与你 shell 里的是同一个命令，唯独 `maxx show` 仅在你当前这一轮的 `shell` 调用里生效。

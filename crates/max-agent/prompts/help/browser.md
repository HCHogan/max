常驻浏览器（`max-browser.service` & `/run/max/browser.js`）：
  - VM 常驻一个无头 Chromium（CDP `http://127.0.0.1:9222`，profile 在 `/work/.max/chromium`），标签页和登录态在多次调用间保留直到 VM 重启。群聊中只登录你自己的测试号；私聊中可按对方要求登录。
  - Node 脚本调用方式：
    ```js
    import * as max from '/run/max/browser.js';
    import { tools } from '/run/max/tools.js';

    const page = await max.page();        // 获取最近标签页；max.browser() 返回 BrowserContext
    await page.goto('https://example.com');
    const tree = await max.snapshot(page, { selector: 'main', depth: 6 }); // 可访问性树，带 [ref=e5]
    console.log(tree);
    await page.locator('aria-ref=e5').click();
    await tools.show(await page.screenshot()); // 截图给自己看（仅在当前轮 shell 中生效）
    process.exit(0);                      // 连着 CDP 的进程不会自动退出，结束时务必显式退出
    ```
  - 默认动作超时 10 秒、导航超时 30 秒（可传 `timeout` 覆盖）。页面跳转或 DOM 结构变化后旧 `ref` 会失效，重新 `max.snapshot(page)` 即可。
  - 自定义启动参数（如加载扩展 `--load-extension=/work/ext/xxx`）：每行一个参数写进 `/work/.max/chromium-flags`，然后执行 `systemctl restart max-browser`（会关闭现有标签页）。
  - 常见网站 CLI（如 `@jackwener/opencli`）可设环境变量 `OPENCLI_CDP_ENDPOINT=http://127.0.0.1:9222` 复用本机浏览器的登录状态（注意它会导航占用一个标签页）。

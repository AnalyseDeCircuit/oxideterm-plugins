# Eternal Terminal

为 OxideTerm 提供 Eternal Terminal (ET) 持久化远程连接，支持断网、切网与休眠后的自动续传、完整滚屏、tmux `-CC` 以及本地/反向端口转发（`-t`/`-r`）与 ET Jumphost。远端需要安装 `etserver` / `etterminal` 并允许 ET TCP 端口（默认 `2022`）通信。

插件只负责 ET v6 协议加密、序列号续传、心跳 RTT 与端口转发。SSH 认证、跳板引导、终端渲染、录制和界面由主程序管理。插件没有额外标签页或侧边栏入口。

需要 OxideTerm 2.5.0 之后的更新版本（`>2.5.0`）。插件运行时为 `helper`（`feature: "terminal-transport"`, `protocol: "oxideterm-et"`, `protocolVersion: 1`）；会话 `client_id` 与 `passkey` 仅通过私有二进制管道传入，不进入命令行参数或环境变量。更新、禁用、卸载会停止当前 ET 会话并回收子进程。

在市场仓库根目录运行：

```sh
node scripts/build-remote-desktop.mjs et
node scripts/verify-et.mjs
```

`src/wire.rs` 与 `src/tunnels.rs` 保存版本 1 的私有管道协议与隧道规则定义，与宿主 `oxideterm-et` 一致。修改协议时须同步两端并递增协议版本。

六平台构建由 `.github/workflows/remote-desktop.yml` 执行，每个平台验证归档内的可执行文件、私有二进制管道握手、分片输入输出、窗口缩放与退出。

插件代码采用 GPL-3.0-only，第三方依赖许可证随归档中的 `THIRD_PARTY_NOTICES.txt` 一并分发。

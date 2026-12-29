# VNC

为 OxideTerm 提供独立更新的远程桌面协议引擎。安装并启用后，从现有连接页面使用；画面、输入、凭据与 SSH 网关仍由应用管理。

要求 OxideTerm >2.2.1。每个版本提供 macOS、Linux、Windows 的 x64 和 ARM64 独立包。

从仓库根目录使用 Rust 1.97.0 运行 node scripts/build-remote-desktop.mjs vnc，然后运行 node scripts/verify-remote-desktop.mjs vnc。

连接可直连、经 SOCKS5、经 UltraVNC Mode II 中继或监听服务端回连。需要旧式认证的连接可启用兼容模式，使用 Apple Remote Desktop、Tight UnixLogin 或 MS-Logon II。低色深可选 RGB332（8 位）和 RGB565（16 位）。全色模式支持 ZYWRLE；高画质设置优先保留无损色度，不启用小波压缩。TightVNC 服务端允许上传时，可在文件面板中打开目标目录并选择本地文件上传。

RealVNC 的 RSA-AES 连接支持 128 和 256 位密钥。首次连接先核对服务器公钥指纹；仅加密登录、不加密桌面的 `RA2ne` 和 `RAne256` 需要启用旧式认证，并逐次确认。

## 慢速网络与屏幕共享

新版宿主的状态栏显示最近一个采样周期内面积最大矩形的实际编码、每秒解码的画面更新数以及接收速率。速率统计整个 RFB 流（含音频和文件），不计 SSH 或 TLS 封装。悬停可查看更新方式与服务器能力。延迟优先使用 Fence 往返时间；没有 Fence 时，连续两次以上有效的增量响应才给出请求到首字节的估算（≈），其中可能包含服务器等待画面变化的时间。没有可用样本时显示「—」。旧宿主不接收此事件，旧插件仍显示原有的能力摘要。

插件按持续的接收等待、吞吐量、解码耗时和输出积压调整编码优先级，最终由服务端选择。RGB565、RGB332 均可使用 Tight、ZRLE 和 Hextile；RGB332 不请求 JPEG。轮询时收到像素矩形头才提前请求下一次更新，不一次发送多个请求；[RFB 规范 §7.5.3](https://www.rfc-editor.org/rfc/rfc6143.html#section-7.5.3) 允许服务器合并多个请求。连续更新模式不叠加轮询。

macOS 屏幕共享可能返回 [RFB 3.889 横幅](https://github.com/novnc/noVNC/issues/58)。此时仍协商标准 RFB 3.8，优先提供 ZRLE、Tight 和 Zlib，不因横幅改变认证要求。这里使用的是标准 VNC，不是 [Apple 高性能屏幕共享](https://support.apple.com/en-ca/guide/mac-help/mchl1883115d/27/mac/27)。排查 SSH 网关卡顿时，请保持分辨率与色深相同，分别观察直连和隧道中持续滚动时的编码、帧率与延迟；静止画面的低帧率不代表连接慢。

许可证：GPL-3.0-only。

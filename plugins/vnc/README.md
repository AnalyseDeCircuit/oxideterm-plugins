# VNC

为 OxideTerm 提供独立更新的远程桌面协议引擎。安装并启用后，从现有连接页面使用；画面、输入、凭据与 SSH 网关仍由应用管理。

要求 OxideTerm >2.2.1。每个版本提供 macOS、Linux、Windows 的 x64 和 ARM64 独立包。

从仓库根目录使用 Rust 1.97.0 运行 node scripts/build-remote-desktop.mjs vnc，然后运行 node scripts/verify-remote-desktop.mjs vnc。

连接可直连、经 SOCKS5、经 UltraVNC Mode II 中继或监听服务端回连。需要旧式认证的连接可启用兼容模式，使用 Apple Remote Desktop、Tight UnixLogin 或 MS-Logon II。低色深可选 RGB332（8 位）和 RGB565（16 位）。全色模式支持 ZYWRLE；高画质设置优先保留无损色度，不启用小波压缩。TightVNC 服务端允许上传时，可在文件面板中打开目标目录并选择本地文件上传。

RealVNC 的 RSA-AES 连接支持 128 和 256 位密钥。首次连接先核对服务器公钥指纹；仅加密登录、不加密桌面的 `RA2ne` 和 `RAne256` 需要启用旧式认证，并逐次确认。

本地开发版使用相邻 `OxideTerm` 工作区的共享协议，配套宿主与插件一起使用。

许可证：GPL-3.0-only。

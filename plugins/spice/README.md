# SPICE 远程桌面插件

基于 [OxideSpice](https://github.com/AnalyseDeCircuit/OxideSpice) 的 OxideTerm 原生 SPICE 虚拟机控制台插件。

## 支持能力
- 原生 SPICE 画面显示（LZ / GLZ / QUIC / LZ4 / JPEG / MJPEG）、光标形状与动态分辨率/多显示器布局
- TLS 加密连接（自定义 CA 证书、`host-subject`、`tls-ciphers`）、HTTP/HTTPS CONNECT 代理与 `.vv` 文件导入
- 双向剪贴板（文本与图片）、PCM 音频播放
- WebDAV 目录共享（按会话授权只读/可写）
- 纯 Rust 虚拟 USB 光驱（会话内挂载/弹出本地 ISO 镜像）
- VD Agent 文件上传与运行时图像压缩/视频编码切换

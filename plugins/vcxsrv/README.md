# VcXsrv X11 运行时

需要 OxideTerm `>2.5.4` 和对应架构的 Microsoft Visual C++ 2015–2022 运行库。请根据 OxideTerm 的架构选择 Windows x64 或 ARM64 原生 ZIP。

在插件管理器从本地 ZIP 安装并批准原生进程权限。打开 SSH 连接的 X11 转发，优先选用不受信任模式，再建立新终端。远端 sshd 需要允许 X11 转发并安装 xauth。可在远端运行 xdpyinfo 验证。

显式设置的 DISPLAY 优先，例如 `:0` 对应本机 TCP 6000 端口。未设置 DISPLAY 时，第一次请求 SSH X11 转发会启动共享的 VcXsrv 进程。停用、升级、卸载插件或退出宿主会关闭它及其窗口。服务器只监听 127.0.0.1，使用独立授权文件，默认关闭剪贴板。无需关闭访问控制或修改防火墙。

传统 X11 程序可用内置的 `fixed`、`6x13`、`cursor` 以及随包的 `7x13`、`8x13`、`9x15`、`10x20` 和部分粗体。可在远端用 `xlsfonts -fn 9x15` 检查。Xft 程序使用远端机器上的字体和 Fontconfig。

不受信任的转发不提供 GLX。仅在信任远端主机和程序时才考虑受信任转发。间接 GLX 依赖本机 WGL 和显卡驱动，应用可用的 OpenGL 版本可能低于驱动版本。包内没有 Mesa 软件渲染器。

## 构建与验证

在 x64 Windows 上安装 VS 2022 C++ 构建工具、Windows SDK、Git for Windows、Python 3.13、Node.js 22、PowerShell 7 和 7-Zip。交叉编译需要 ARM64 C++ 工具和 SDK 库。每个架构使用独立的干净构建目录，路径应使用无空格的 ASCII 字符。在插件仓库根目录运行以下命令。

```sh
npm ci --ignore-scripts
node scripts/release-plugin.mjs prepare plugins/vcxsrv --host-repo ../oxideterm
pwsh -File plugins/vcxsrv/scripts/build.ps1 -Arch x64
pwsh -File plugins/vcxsrv/scripts/build.ps1 -Arch arm64
```

脚本固定上游提交并校验下载哈希。仅从同版安装器提取键盘数据和 Misc Fixed 位图字体，根据 BDF 源文件核对字名，生成字体索引和别名。两种架构的可执行文件和 DLL 均从打过补丁的源码构建。

在对应机器上运行 `python plugins/vcxsrv/scripts/verify.py arm64 <ZIP 路径>`，x64 机器将参数换成 `x64`。脚本验证监听地址、鉴权、权限隔离和字体。追加 `--glx` 可在本机受信任的测试连接中验证绘制和像素回读。

源码包包含上游源码、补丁、键盘数据和选用的字体。在解包目录执行 `npm install --ignore-scripts fflate@0.8.3` 和 `pwsh -File scripts/build.ps1 -Arch arm64 -Cache .` 即可重建 ARM64 包。许可和来源见 NOTICE。

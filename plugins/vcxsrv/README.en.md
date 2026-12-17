# VcXsrv X11 Runtime

Requires OxideTerm `>2.5.4` and the corresponding Microsoft Visual C++ 2015–2022 runtime. Pick the native Windows x64 or ARM64 ZIP matching the OxideTerm host.

Install the local ZIP, approve native process execution, enable X11 forwarding on an SSH connection and open a new terminal. Prefer untrusted forwarding. The SSH server must allow X11 forwarding and have xauth installed. Check with xdpyinfo on the remote host.

An explicit DISPLAY takes precedence. For example, `:0` uses local TCP port 6000. Otherwise the first SSH X11 request starts a shared X server. Disabling, upgrading, uninstalling or quitting closes its windows. The host supplies a private authorization file and disables clipboard sharing. The server only listens on 127.0.0.1. No firewall changes are required.

Classic X11 clients can use the built-in `fixed`, `6x13` and `cursor` fonts, plus `7x13`, `8x13`, `9x15`, `10x20` and selected bold faces. Check with `xlsfonts -fn 9x15` on the remote host. Xft clients use fonts and Fontconfig on the remote host.

Untrusted forwarding hides GLX. Only consider trusted forwarding when you trust the remote host and its applications. Indirect GLX uses local WGL and the graphics driver. The OpenGL version available to applications may be lower than the driver version. No Mesa software renderer is bundled.

## Build and verification

Build on Windows x64 with VS 2022 C++ tools, Windows SDK, Git for Windows, Python 3.13, Node.js 22, PowerShell 7 and 7-Zip. Install the ARM64 cross tools and SDK libraries for ARM64 builds. Use a fresh ASCII path without spaces for each build. Run these commands from the marketplace root.

```sh
npm ci --ignore-scripts
node scripts/release-plugin.mjs prepare plugins/vcxsrv --host-repo ../oxideterm
pwsh -File plugins/vcxsrv/scripts/build.ps1 -Arch x64
pwsh -File plugins/vcxsrv/scripts/build.ps1 -Arch arm64
```

Downloads are hash pinned. The build extracts only keyboard data and Misc Fixed bitmap fonts from the matching upstream installer. It checks font names against the BDF sources and generates the index and aliases. All executables and DLLs are built from patched sources.

Run `python plugins/vcxsrv/scripts/verify.py arm64 <package.zip>` on ARM64 or substitute `x64` on x64. This checks listeners, authentication, trust restrictions and core fonts. Add `--glx` to test drawing and pixel readback on a trusted local connection.

The source archive includes upstream sources, patches, keyboard data and selected fonts. In the extracted directory run `npm install --ignore-scripts fflate@0.8.3` and `pwsh -File scripts/build.ps1 -Arch arm64 -Cache .` to rebuild the ARM64 package. See NOTICE for source and licenses.

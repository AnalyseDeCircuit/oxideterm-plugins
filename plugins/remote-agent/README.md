# OxideTerm Remote Agent

面向 Linux SSH 远端主机的按需 Remote Agent 二进制包（`x86_64-linux-musl` 与 `aarch64-linux-musl`）。

- **纯数据分发（`manifest-only`）**：不在本机执行任何插件代码，不声明本地执行权限。
- **完整性与格式校验**：安装及上传至远端 SSH 主机前均强制校验 Linux ELF 魔数与 SHA-256 摘要。
- **兼容性**：需要 OxideTerm `>2.5.0`（2.5.1 及以上），对应 Agent 协议兼容版本 `7`。

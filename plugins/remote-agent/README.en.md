# OxideTerm Remote Agent

On-demand Linux remote agent binaries (`x86_64-linux-musl` and `aarch64-linux-musl`) uploaded to SSH hosts for fast remote IDE file operations.

- **Manifest-only distribution**: Never executed on the local desktop host and declares no local runtime or capabilities.
- **Verified before upload**: Every bundled binary is validated as a Linux ELF executable with a matching SHA-256 digest at install time and prior to SSH upload.
- **Compatibility**: Requires OxideTerm `>2.5.0` (2.5.1+) with remote agent compatibility version `7`.

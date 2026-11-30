# SPICE Remote Desktop Plugin

Native SPICE virtual machine console plugin for OxideTerm powered by [OxideSpice](https://github.com/AnalyseDeCircuit/OxideSpice).

## Capabilities
- Native SPICE display (LZ / GLZ / QUIC / LZ4 / JPEG / MJPEG), hardware cursor shapes, dynamic resize and multi-monitor layout
- TLS encryption (custom CA PEM, `host-subject`, `tls-ciphers`), HTTP/HTTPS CONNECT proxy, and `.vv` file import
- Bidirectional clipboard (text and images) and PCM audio playback
- Multiplexed WebDAV shared folder (per-session read-only or writable grant)
- Pure-Rust virtual USB CD-ROM (mount/eject local ISO images during a session)
- VD Agent file upload and runtime image compression / video codec tuning

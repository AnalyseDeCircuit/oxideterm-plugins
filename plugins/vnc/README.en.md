# VNC

An independently updated remote desktop engine. Install and enable it, then use the existing connection form. OxideTerm owns the native viewer, input, credentials and SSH gateway.

Requires OxideTerm >2.2.1. Native x64 and ARM64 packages for macOS, Linux and Windows.

From the repository root with Rust 1.97.0, run node scripts/build-remote-desktop.mjs vnc followed by node scripts/verify-remote-desktop.mjs vnc.

Choose direct, SOCKS5, UltraVNC Mode II repeater, or reverse listening according to the connection. For servers requiring Apple Remote Desktop, Tight UnixLogin or MS-Logon II, opt in to legacy authentication. Select 8-bit RGB332 or 16-bit RGB565 for reduced colour depth. Full colour also supports ZYWRLE at balanced and performance quality settings. When a TightVNC server permits uploads, open the destination in the file panel and select local files to upload.

RealVNC RSA-AES supports 128- and 256-bit keys. Compare the server’s public-key fingerprint on first connection. Authentication-only RA2ne and RAne256 leave the desktop unencrypted and require legacy mode and confirmation for each session.

For local development, place the `OxideTerm` checkout next to this repository and use the matching host and helper.

License: GPL-3.0-only.

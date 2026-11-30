# RDP

An independently updated remote desktop engine. Install and enable it, then use the existing connection form. OxideTerm owns the native viewer, input, credentials and SSH gateway.

Requires OxideTerm >2.2.1. Native x64 and ARM64 packages for macOS, Linux and Windows.

## 0.1.3

- Separate the protocol client build number from the plugin version so xrdp 0.9.x does not classify the client as a legacy version without desktop resizing support.

## 0.1.2

- Synchronize the initial single-monitor desktop size when DisplayControl becomes ready, without waiting for another window resize.
- Resize the desktop and update monitor layouts over the existing connection instead of forcing a reconnect.
- Keep the current desktop visible until the server confirms a change, including when a resize is ignored.
- Preserve graphics epoch ordering when manually reconnecting after dynamic display changes.

From the repository root with Rust 1.97.0, run node scripts/build-remote-desktop.mjs rdp followed by node scripts/verify-remote-desktop.mjs rdp.

The connection form accepts a domain, start program and working directory, including via `.rdp` import. Exported files omit the login password. Kerberos negotiation still uses the supplied domain credentials. When OpenH264 is installed, the client can negotiate AVC444.

In the RDP connection form, choose a read-only folder to expose as `\\tsclient\Shared` for this connection. Saving, exporting or reopening the profile does not share the folder. Enable **Share the default printer** to send print jobs to the local queue. macOS and Linux use CUPS `lp`; Windows uses the default spooler queue and requires a matching printer driver on the remote server.

For local development, place the `OxideTerm` checkout next to this repository and use the matching host and helper.

On macOS and Linux, a concurrent local save takes precedence over restoring a file after a failed remote deletion. If the original name is taken, the preserved item keeps its name inside a hidden `.oxideterm-delete-<UUID>` folder in the same local directory.

License: GPL-3.0-only.

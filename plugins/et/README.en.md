# Eternal Terminal

Persistent Eternal Terminal (ET) remote connections using OxideTerm's native terminal, saved profiles, full scrollback, `tmux -CC`, local/reverse port forwarding (`-t`/`-r`), and ET jumphost support. The remote host needs `etserver`/`etterminal` and reachable ET TCP (port `2022` by default).

The plugin owns ET v6 encryption, sequence-backed catchup recovery, keepalive RTT, and ET tunnel forwarding. The host retains SSH authentication, bootstrap, terminal rendering, recording, and UI. No additional tab or sidebar entry is registered.

Requires an OxideTerm release newer than 2.5.0 (`>2.5.0`). The runtime is `helper` (`feature: "terminal-transport"`, `protocol: "oxideterm-et"`, `protocolVersion: 1`). Session `client_id` and `passkey` travel through the private binary pipe only, never command-line arguments or environment variables. Updating, disabling, or removing the plugin stops active ET helper processes.

From the marketplace root:

```sh
node scripts/build-remote-desktop.mjs et
node scripts/verify-et.mjs
```

`src/wire.rs` and `src/tunnels.rs` carry pipe protocol version 1 and tunnel specs matching the host's `oxideterm-et` crate. Update both endpoints and advance the protocol version when changing this contract.

`.github/workflows/remote-desktop.yml` builds six native platforms and verifies the executable from each archive, private binary pipe handshake, fragmented input/output framing, resize, and shutdown.

Plugin code is GPL-3.0-only; third-party dependency notices are included in `THIRD_PARTY_NOTICES.txt` inside each package.

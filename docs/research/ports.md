# Published ports on Windows

Run `wisp doctor` while the engine and the container are running. The Published ports row also appears in Troubleshoot. Look up the container for a reported address with `docker --context wisp ps` and check its mappings with `docker --context wisp port <container>`.

The separate Windows Firewall row shows [active profile policies](../config.md#hostdockerinternal). It cannot tell which profile handles a connection, evaluate individual rules or inspect the Hyper-V firewall. A warning on one profile can coexist with a successful loopback probe.

## What the check measures

The check opens a TCP connection from Windows and closes it without sending application data. A successful connection proves that a listener accepted the handshake. Another process can own the port, so confirm the response with the application's client. A failed connection may also mean that the application is still starting. Check its logs, its listening address inside the container, WSL forwarding and firewall policy.

- A wildcard publish on `0.0.0.0` is checked at `127.0.0.1`, and `::` at `::1`. Explicit loopback addresses keep their original address.
- Exposed ports without a public mapping are ignored. Other host addresses are left untested to avoid connecting to arbitrary destinations. UDP needs a protocol-specific reply to demonstrate delivery.
- Identical TCP targets are checked once. Wisp sorts each address family separately, then alternates IPv4 and IPv6 until one runs out. Up to 128 targets are eligible. Up to eight probes run at once with a 400 ms timeout per connection and two seconds overall. The report lists up to five failures in address order.
- The untested count separates UDP, other protocols, unsupported addresses and incomplete TCP checks. An incomplete check can mean the target limit or overall time budget was reached. It says nothing about whether the port is open. Check that particular service with its normal client.

The **Host gateway settings** row covers the opposite direction, from a container to Windows. A manual `host-gateway-ip` or `host-gateway-ips` under `docker.daemon` overrides automatic address selection. The report identifies this override without showing private addresses. Verify it after a VPN or network change.

## Forwarding matrix

The automated tests use a Windows loopback listener and Docker API fixtures. They exercise the doctor check independently of WSL. The NAT cells were measured on 13 December 2026 on Windows 11 x64 (WSL 3.0.5.0, kernel 6.18.58.1-1) with an isolated test engine ([#21](https://github.com/arellak/Wisp/issues/21)). The mirrored cells were measured the same day on the same host with `networkingMode=mirrored` and `hostAddressLoopback=true`, a VPN active, after the fixes for [#280](https://github.com/arellak/Wisp/issues/280) and [#281](https://github.com/arellak/Wisp/issues/281).

| Published host address | TCP NAT | UDP NAT | TCP mirrored | UDP mirrored |
| --- | --- | --- | --- | --- |
| `0.0.0.0` | Works | Works | Works | Works |
| `127.0.0.1` | Works | Works | Works | Works |
| `[::]` | Works | Works | Limitation | Limitation |
| `[::1]` | Works | Works | Limitation | Limitation |

**Mirrored mode limitation.** WSL's mirrored mode does not carry connections to Windows `::1` into the VM, even for a listener without Docker (Microsoft documents `::1` as unsupported there). IPv6 publishes cannot be reached through Windows `[::1]`; use `127.0.0.1`. Before #281, every mirrored cell timed out: Windows-loopback traffic arrives on `loopback0` from `127.0.0.1`, and Docker's NAT and raw rules redirected or dropped it. The agent now exempts that traffic with the default iptables backend.

UDP in NAT mode failed for every address before [#275](https://github.com/arellak/Wisp/issues/275): the service answered inside its container, but a datagram from Windows loopback got an ICMP port unreachable (`os error 10054`), because WSL forwards `localhost` only to listening TCP sockets. Windows did reach the VM's own address over UDP, but a port published on `127.0.0.1`, `::` or `::1` is reachable only from the VM's loopback. wispd now relays published UDP ports itself ([UDP ports](../config.md#published-udp-ports)); the UDP column was measured again with it on 13 December 2026.

### Run the disposable matrix

Use a dedicated Windows host already configured for the desired mode. This run starts a WSL engine, pulls `python:3-alpine` and briefly publishes random ports, including wildcard bindings. Use a private test network. Do not change networking mode on a shared VM.

With the matching `WISP_TEST_DISTRO_TARBALL` and the CLI bundle in `dist`, set `WISP_TEST_PORT_MATRIX` to `nat` or `mirrored` for the actual host mode. Leave the login, reset and host HTTP scenarios unset. Run `cargo test -p wispd docker_cli_through_the_relay_on_both_transports -- --ignored --nocapture`. Before publishing ports, the fixture runs [`wslinfo --networking-mode`](https://github.com/microsoft/WSL/blob/master/src/linux/init/wslinfo.cpp) inside the disposable distro. If the command is unavailable, the active mode is unsupported or the guest reports a different mode, the matrix stops without recording results. This catches fallback to NAT when mirrored mode was requested. The fixture never edits WSL settings.

The test checks the service inside the container before attempting a Windows loopback exchange. Each service only echoes its own per-run marker. The test removes each container and collects failures across the eight cases before returning. If `WISP_TEST_HOST_HTTP_PORT` is set too, the host HTTP test runs even if a port failed. Record each result under the active mode printed for that check. A matrix mode mismatch still prevents port publication. It skips the large image transfer suite. Record the results above only after running the corresponding mode.

### Integration procedure

1. Use a disposable `wisp-test-*` distro, unique pipes and temporary `WISP_HOME`. Record the Windows build, WSL version and active networking mode. Use hosts already configured for each mode.
2. In the test engine, publish a TCP or UDP echo service at the address in the row with a dynamically allocated host port. Record the actual mapping from the engine. Check that the service answers from inside its container first.
3. From Windows send a unique payload to the corresponding loopback address and mapped port. Require the exact payload back within two seconds. Record bind errors, refusals, timeouts and wrong responses separately. Compare the TCP result with doctor.
4. Remove the container, stop the test daemon and unregister the disposable distro even on failure. Record any failing cell with its limitations or a linked issue.

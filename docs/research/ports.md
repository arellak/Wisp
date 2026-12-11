# Published ports on Windows

Run `wisp doctor` while the engine and the container are running. The Published ports row also appears in Troubleshoot. Look up the container for a reported address with `docker --context wisp ps` and check its mappings with `docker --context wisp port <container>`.

## What the check measures

The check opens a TCP connection from Windows and closes it without sending application data. A successful connection proves that a listener accepted the handshake. Another process can own the port, so confirm the response with the application's client. A failed connection may also mean that the application is still starting. Check its logs, its listening address inside the container, WSL forwarding and firewall policy.

- A wildcard publish on `0.0.0.0` is checked at `127.0.0.1`, and `::` at `::1`. Explicit loopback addresses keep their original address.
- Exposed ports without a public mapping are ignored. Other host addresses are left untested to avoid connecting to arbitrary destinations. UDP needs a protocol-specific reply to demonstrate delivery.
- Identical TCP targets are checked once. The first 128 sorted targets are eligible. Up to eight probes run at once with a 400 ms timeout per connection and two seconds overall. Outstanding targets count as untested. The report lists up to five failures in address order.

## Forwarding matrix

The automated tests use a Windows loopback listener and Docker API fixtures. They exercise the doctor check independently of WSL. The end-to-end cells below still need measurements on isolated Wisp test engines.

| Published host address | TCP NAT | UDP NAT | TCP mirrored | UDP mirrored |
| --- | --- | --- | --- | --- |
| `0.0.0.0` | Pending | Pending | Pending | Pending |
| `127.0.0.1` | Pending | Pending | Pending | Pending |
| `[::]` | Pending | Pending | Pending | Pending |
| `[::1]` | Pending | Pending | Pending | Pending |

### Proposed integration procedure

1. Use a disposable `wisp-test-*` distro, unique pipes and temporary `WISP_HOME`. Record the Windows build, WSL version and active networking mode. Use hosts already configured for each mode.
2. In the test engine, publish a TCP or UDP echo service at the address in the row with a dynamically allocated host port. Record the actual mapping from the engine. Check that the service answers from inside its container first.
3. From Windows send a unique payload to the corresponding loopback address and mapped port. Require the exact payload back within two seconds. Record bind errors, refusals, timeouts and wrong responses separately. Compare the TCP result with doctor.
4. Remove the container, stop the test daemon and unregister the disposable distro even on failure. Record any failing cell with its limitations or a linked issue.

# Container domains on Windows

Wisp can forward HTTP and TLS connections to selected services on a Docker bridge.
No Docker port publication is needed. The feature is off by default. Use it on
a trusted single-user development machine. Like other loopback endpoints, these
ports are reachable by other local accounts and browsers. A name selects a service,
it does not authenticate the client. Keep application authentication enabled.

## One-time DNS setup

Wisp does not change Windows DNS policy. During setup, check with your administrator
that `.wisp.local` is free. If appropriate, run the following in elevated PowerShell
once and keep the returned rule name for removal. Skip this step if an existing
policy covers the namespace. Never replace a managed rule.

```powershell
Get-DnsClientNrptPolicy -Effective
Add-DnsClientNrptRule -Namespace '.wisp.local' -NameServers '127.0.0.73' -Comment 'Wisp container domains' -PassThru
```

This machine-wide rule directs the suffix to a loopback resolver. It remains in
effect when Wisp exits. Avoid shared hosts where another process could occupy
that address. To undo setup, remove the domain entries in Wisp and use
`Remove-DnsClientNrptRule -Name '<saved rule name>'` for just this rule.
Remove the rule before uninstalling. Applications that bypass Windows DNS, use
multicast DNS for `.local` or send requests through a corporate proxy may need
a local exception.

## Try a Compose service

1. Start Wisp. In a disposable directory put the following in `compose.yaml`.
   No `ports` section is needed.

   ```yaml
   services:
     web:
       image: nginx:alpine
   ```

2. Run `docker --context wisp compose -p myproject up -d`. As your normal user,
   add the following table using `wisp config edit`. The value is the TCP port
   **inside** the container. A single label instead of `web.myproject` selects
   an exact container name.

   ```toml
   [docker.domains]
   "web.myproject" = { http = 80 }
   ```

3. Run `Resolve-DnsName web.myproject.wisp.local -Type A` and
   `curl.exe http://web.myproject.wisp.local`. Expect a `127.73.x.y` address
   and the nginx page. After a container recreation, new connections look up
   the current address. A stopped service cannot be contacted.
4. Remove the entry and run `docker --context wisp compose -p myproject down`.
   Check that the alias disappears. Stopping the engine also closes the resolver,
   listeners and open connections. A DNS query cannot start WSL.

Use up to 32 entries with lowercase ASCII letters, digits and internal hyphens.
Use `service.project` for the [Compose service and project labels](https://docs.docker.com/reference/compose-file/container-spec/).
One-off Compose tasks are excluded from service lookups. Wisp selects the first
running match with a private IPv4 address on a bridge. This is not a load balancer.
An address collision requires renaming a service. If UDP 53 on 127.0.0.73 or
a selected TCP endpoint is occupied, the domain group stays off and wispd logs
a warning. Release the conflicting endpoint and restart the engine.

### Optional HTTPS

For a service configured to terminate TLS on port 8443, use
`"web.myproject" = { http = 80, https = 8443 }`. Either port can be omitted.
For development, provision a certificate for `web.myproject.wisp.local` with
an approved local CA such as [mkcert](https://github.com/FiloSottile/mkcert).
Configure the service with its leaf certificate and key. Keep the CA private
key out of the container. Wisp passes TLS through unchanged and never creates
a trust root. Check with `curl.exe https://web.myproject.wisp.local` using
normal certificate verification.

## Design and verification

- A [suffix-specific NRPT rule](https://learn.microsoft.com/en-us/powershell/module/dnsclient/add-dnsclientnrptrule)
  leaves adapter DNS and unrelated names alone. A hosts-file manager would need
  repeat elevation or a privileged writer. A per-interface DNS service would
  also need to forward unrelated queries. Wisp answers only ordinary UDP IN
  questions for its suffix, with zero-TTL A records and no IPv6 answers.
- [NAT and mirrored WSL networking](https://learn.microsoft.com/windows/wsl/networking)
  have different reachability constraints. Routing a whole Docker subnet can
  conflict with VPN addresses. The daemon instead binds a per-name loopback
  address and uses the existing Docker transport for discovery. A contained
  `wsl.exe` child runs the bundled BusyBox nc in the managed guest for each
  connection. No shell command, guest route, firewall rule or host adapter change
  is involved. At most 32 clients can be active. Active requests count toward
  idle shutdown. This trades process startup time for compatibility with the
  existing agent protocol.
- The steps above are a proposed live check on both NAT and mirrored hosts.
  Repeat with a different service port, a stopped engine, an occupied endpoint
  and a trusted TLS fixture. Unit tests cover DNS messages, loopback socket
  release, configuration and target selection.

# Performance reporting

Wisp uses coarse measurements to compare engine startup, memory and CPU use across releases and machine classes. **Performance telemetry is on by default**, including when an older config omits the preference. The receiver is separate from the static website. A build without a configured receiver sends nothing.

## Opt out

Check **Turn off sharing Wisp performance and PC specs** during setup, or pass `WISP_NO_TELEMETRY=1` for a silent install. This also works before the first engine start.

After installation, turn off **Settings → General → Privacy → Share performance telemetry** and click **Apply**. The equivalent PowerShell commands disable reporting and show the saved preference.

```powershell
wisp config set general.telemetry false
wisp config get general.telemetry
```

Wisp stores the choice in `config.toml` under `[general]`. The CLI works with or without a running daemon. Opting out drops a pending sample and prevents new requests. A request already in flight cannot be recalled. No history is queued for later delivery. Updating Wisp or resetting preferences in the GUI preserves your choice. Deleting the configuration file restores the defaults. To opt back in, set the same key to `true`. Update checks and manually created diagnostic files are separate.

## What leaves the machine

See the [example report](../telemetry/report.json) and [complete bucket boundaries](../telemetry/README.md#wire-format). Each numeric bucket is an index. Missing readings are null.

- Wisp sends the numeric release, CPU architecture, ranges for available logical processors and physical RAM, Windows generation and WSL software major version.
- Startup measures time between the daemon observing **Starting** and **Running** or **Failed**. Cold and warm are estimates based on whether the shared WSL VM process was visible as startup began. Unknown marks an unavailable probe. These times differ from [the end-to-end Docker benchmark](benchmarks.md).
- Wisp uses the daemon’s working set, engine cgroup memory, engine CPU time over the sampling interval (100% equals one logical processor) and an active container count. It uses existing engine polls. It never attributes other distributions’ memory to Wisp.
- Reports exclude account, device and installation identifiers, IP addresses, names, exact timestamps, serial numbers, file paths, image tags, commands, environment variables, credentials, logs and error messages. Wisp sends no individual container records.

## Timing and destination

The installed daemon samples an ordinary engine start, waits 65 seconds after the outcome, then attempts a single HTTPS POST to `/v1/reports`. Wisp drops failures without retrying. It waits at least one hour before sampling another start in the same daemon session. A daemon restart resets that interval. Closing the daemon before delivery drops the sample. Reporting never starts a distro or keeps it running. Checking WSL's software version uses `wsl --version`.

Release builders set `WISP_TELEMETRY_URL` **at compile time** to the full operator-controlled HTTPS URL. There is no built-in public hostname. Publish the exact hostname with the release before distributing an enabled build. Custom instances with a test home, endpoint, distro, bundle or Docker pipe and executables outside the installed bin directory skip reporting. Changing an environment variable after compilation cannot redirect reports.

## Storage and privacy limits

The receiving server necessarily sees a network address during delivery. The [operator setup](../telemetry/README.md#operate-the-service) disables request and address logs and requires the same at every proxy. The service increments daily counters for one comparison dimension at a time and discards the original report. Counters expire after 30 UTC dates. Only operators with database access can run the local summary command. It omits groups and percentile estimates below ten reports.

Coarse data reduces identification risk, but rare combinations can still be distinctive. Reports do not carry a persistent identifier, so the service cannot count unique installations or locate an individual’s earlier contributions. Report counts describe sampled starts. They can be biased by repeated starts, offline machines and opt-outs.

## Building and verification

Follow the [receiver deployment and validation steps](../telemetry/README.md) first. Use a staging hostname you control during testing. The example below uses a reserved placeholder. Replace it with the address of the deployed receiver before building the MSI in a fresh PowerShell session.

```powershell
$env:WISP_TELEMETRY_URL = 'https://reports.example.org/v1/reports'
cargo xtask package -j 2
```

Use the [normal packaging prerequisites](install.md). Distribute the privacy notice and destination with the installer. To build without a receiver, leave the variable unset. Test default-on, opt-out before launch, opt-out during the 65-second window and restart using an isolated staging installation. Check the receiver counters and verify that logs contain no submitted details. Production builds should only use infrastructure configured with the documented privacy controls.

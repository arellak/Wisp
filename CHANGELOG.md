# Changelog

Versions follow the rules in AGENTS.md (GH-294).

## 0.3.1 (2026-12-20)

### Fixes

- keep Docker responsive through bind scans and WSL shutdown (#311, #312)
- track Compose stops and show live engine resource usage (#313, #314)

## 0.3.0 (2026-12-16)

### Features

- image, volume and network details as pages (#299, #300)
- add the Wisp containerd task runtime (#306)
- add an isolated WSL Fast profile with a resident Docker client (#310)

### Fixes

- blame an OOM kill on the engine limit only when it ran out (#308)
- report the actual memory limit in OOM diagnostics (#308)
- reject unregistered default runtime aliases before saving (#309)

## 0.2.0 (2026-12-14)

### Features

- release versions from the commit messages (#294)
- Docker Desktop-style shell, lists and pages (#295, #296, #297, #298, #301, #302, #303)

### Fixes

- start the app and daemon outside their install folder (#282)
- let long log lines and Compose errors scroll (#283)
- show the logo in the sidebar header (#285)
- follow container events for the tray's Containers menu (#284)
- show Stopping… while a container action runs (#286)
- confirm tray engine actions with a notice (#287)
- close the Wisp window when Quit is chosen in the tray (#288)
- log dockerd's BuildKit session health errors at debug (#290)
- show tray notices one after another (#293)

### Performance

- read the bundled release without unpacking the bundle (#289)
- check WSL while the engine VM boots (#291)
- parse relay requests once and reuse daemon connections (#305)


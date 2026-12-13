# Use a separate Windows container engine

Ask your administrator for a trusted Windows Docker Engine with a dedicated
local named pipe. Access to it may grant administrative privileges on the
host. Wisp does not install a service, enable Windows features or change
permissions. The administrator manages Windows image compatibility, isolation
mode and updates. See the [Windows engine study](../research/windows-containers.md).

Replace `team_win` with the pipe name alone. Both commands check for a
successful Docker ping with an `OK` body, Windows OS and Docker API version.
This check cannot authenticate the service owner. Use only a pipe you trust.

```powershell
wisp context windows --pipe team_win
wisp context windows --pipe team_win --save
docker --context wisp-windows ps
docker --context wisp ps
```

Saving registers a user-owned Docker context without changing your current
selection. An existing context pointing elsewhere is preserved. If the
Windows engine is unavailable, commands fail without falling back to Linux.
Wisp's GUI, daemon, mount handling and lifecycle commands continue to manage
Linux only. To disconnect, run `wisp context windows --remove`. It removes
only the context Wisp created and refuses while Docker uses it, so switch away
first, for example with `wisp context use`. The Windows engine itself is not
touched. Wisp uninstall leaves this independent context in place.

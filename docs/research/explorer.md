# Open in Explorer

In **Volumes**, select one volume, choose **Details**, then **Open in Explorer
(read-only)**. In **Containers**, open a container, choose **Files**, browse
to a directory and use **Open in Explorer (read-only)** for that directory.

Wisp opens a temporary ZIP folder in Windows Explorer. The ZIP is marked
read-only. You can copy files out. Changes to a copy never reach Docker.
Reopen the action to refresh the snapshot. Wisp keeps one snapshot per GUI
session and tries to remove it on replacement or when the GUI closes. If
Explorer still holds the archive open or Wisp exits unexpectedly, a
`Wisp-Explorer-*` directory can remain in the user's temporary folder.
Treat the contents as sensitive and untrusted. Avoid opening executable files.

The same limits as the container file browser apply, 1 GiB of input and
100,000 archive entries. Choose a smaller directory if needed. Links, special
files, non-UTF-8 paths and names Windows cannot represent are omitted and
counted. An active writer can change data during a read. Use the existing
volume export action when you need the original Linux permissions and owners.

## Why an archive

- The [Docker archive API](https://docs.docker.com/reference/api/engine/version/v1.57/operations/ContainerArchive/)
  reads a container directory without starting a process inside the image.
  For a named volume, the existing volume helper mounts it read-only on a
  container that is never started. Wisp removes that helper before opening
  Explorer. Files stream directly from tar into ZIP without host extraction.
- A direct `\\wsl.localhost\wisp` path depends on the distro's storage layout
  and [the default Linux user's permissions](https://learn.microsoft.com/en-us/windows/wsl/file-permissions).
  It can start a stopped distro and can expose writable Docker internals.
  Container layers also do not correspond to a single stable directory there.
- A [ProjFS provider](https://learn.microsoft.com/en-us/windows/win32/projfs/projected-file-system)
  could load data on demand but would need the optional Windows feature,
  enumeration and caching callbacks, and a policy for changes after hydration.
  A shell namespace extension adds registration and Explorer integration.
  An agent SMB or 9P server would need an extra transport, authentication and
  lifecycle management. The snapshot works without a share, driver or new service.

## Proposed Windows check

1. Use a disposable engine and a small volume containing a nested text file,
   an empty directory and a symbolic link. Mount it in a test container.
2. Open the volume from Details and check that Explorer lists the directory
   and file with their original data. Verify the link was skipped and reported.
3. Copy the file to another location and edit the copy. Read the original in
   the guest and verify its contents did not change.
4. Open the directory from the container's Files tab. Check that replacing
   the previous snapshot and closing the GUI releases the temporary archives.
   Verify the volume helper is gone, including after a failed archive read.

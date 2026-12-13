# Scheduled volume backups

Backups are off by default. Archives are unencrypted tar files that can contain credentials and application data. Choose a trusted folder with restricted access. For databases and other applications that write multiple files together, pause writes or make an application-level dump before the export.

## Set a schedule

1. In **Volumes**, select one volume and open **Backups**.
2. Enter an existing local folder, for example `D:\Backups`. Use a direct local path without mapped drives, junctions or symlinks.
3. For an existing network folder such as `\\server\share\backups`, enter the UNC path and explicitly allow repeated transfers to that share. Wisp uses your Windows session. Never put credentials in the path. Changing the folder resets approval.
4. Choose the interval in hours, the number of local copies to keep and the maximum size per archive. Select **Enable and run**. **Update and run** saves changes and makes the schedule due again.

The standard Wisp daemon checks for due work once per minute while the engine runs. You can close the app. Each worker handles one volume. The first export is due immediately. A stopped engine delays the export until it runs again. Wisp catches up once after missed intervals. The schedule uses elapsed UTC hours and keeps its cadence across timezone and daylight-saving changes.

## Check status and retention

Open **Backups** and select a schedule. **Reload** refreshes its status and discards unsaved changes. An unsuccessful export leaves previous archives in place and becomes eligible for retry after 15 minutes. Check the destination, permissions and available space. The exporter limits each archive to the smaller of your configured size and free space at startup minus 256 MiB.

Files use the name `wisp-volume-<volume>-<Unix time>.tar`. Wisp never replaces an existing archive. Local retention runs after successful publication and only removes older files recorded by this schedule whose size and SHA-256 digest still match. Manage retention on a network share yourself.

**Disable** removes the schedule and keeps the archives. Changing destination leaves prior archives untouched. After the first successful export, Wisp checks the volume creation timestamp on subsequent runs. If you recreate a volume under the same name, disable its old schedule and explicitly enable a new one.

## Restore

1. In **Volumes → Import**, select a completed `.tar` archive and enter a new, unused volume name.
2. Import and verify the restored data before changing application mounts. Importing into a populated volume can overwrite files.
3. Point the application at the restored volume only after verification. Keep the original volume until recovery is complete.

Wisp checks the volume metadata again after mounting it for backup or
restore. When creating a restore destination, Wisp adds a per-request
`dev.wisp.restore-id` label. If another client creates the volume first,
Wisp stops before uploading data. Choose a fresh name after a conflict.
If the volume already exists when you start the import, files with matching
paths can still be overwritten.

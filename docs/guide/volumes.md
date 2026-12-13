# Copy and inspect volume data

Select a volume under **Volumes → Details → Files** to browse a read-only
snapshot. **Refresh** reads it again. Wisp can preview small UTF-8 files up
to 8 KiB. Large volumes may show a partial listing. Use **Open in Explorer
(read-only)** to inspect a separate snapshot.

To make an independent copy, stop applications that write
to the source, choose **Clone**, enter a new name and confirm. Wisp streams the
file archive between two stopped helper containers. The source is mounted
read-only. There is no intermediate tar file on the Windows disk.

Wisp compares the volume's creation time, driver, labels and options before
and after attaching the helper. If these change, refresh the list and check
the volume before retrying. Identical metadata can hide a replacement, and
this check cannot detect writes to files inside the volume.

The destination uses Docker's local driver. Source driver options, labels and
container attachments stay with the source. Wisp checks the destination belongs
to this copy before uploading. It refuses to merge into an existing volume.
If a transfer fails after creation, inspect the partial destination and remove it
only if you are sure it is unused. Use a fresh name when retrying.

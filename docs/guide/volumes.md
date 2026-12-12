# Copy and inspect volume data

Select a volume under **Volumes → Details**. Use **Open in Explorer (read-only)**
to inspect a snapshot. To make an independent copy, stop applications that write
to the source, choose **Clone**, enter a new name and confirm. Wisp streams the
file archive between two stopped helper containers. The source is mounted
read-only. There is no intermediate tar file on the Windows disk.

The destination uses Docker's local driver. Source driver options, labels and
container attachments stay with the source. Wisp checks the destination belongs
to this copy before uploading. It refuses to merge into an existing volume.
If a transfer fails after creation, inspect the partial destination and remove it
only if you are sure it is unused. Use a fresh name when retrying.

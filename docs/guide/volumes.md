# Copy, inspect and empty volume data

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

## Empty a volume

To delete every file in a volume but keep the volume, choose **Empty…** in its
details and type the volume's name to confirm. Wisp removes the volume and
creates it again with the same name, driver and labels, so Compose still finds
it. The next container that mounts it gets a fresh copy of the image's files at
that path, as with a new volume.

Docker refuses while any container uses the volume, stopped containers
included. Remove those containers first; they are listed under **Containers**
in the details. Wisp also stops if the volume was replaced since you opened the
details. Only volumes of the local driver without driver options can be
emptied. A volume with options such as a bind `device` or a network share keeps
its data outside the engine, and creating it again would not delete anything.

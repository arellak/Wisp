//! Collect a bounded snapshot of exactly the files named by the Dockerfile.

use std::{fs, io::Read, path::Path, time::UNIX_EPOCH};

use wisp_platform::drives::{open_regular, redirected};

use super::{MAX_CONTEXT, MAX_FILE, inputs};

pub(super) struct Input {
    file: fs::File,
    metadata: fs::Metadata,
}

impl Input {
    pub(super) fn open(path: &Path, limit: u64) -> Option<Self> {
        let file = open_regular(path).ok()?;
        let metadata = file.metadata().ok()?;
        let size = metadata.len();
        if size > limit {
            return None;
        }
        Some(Self { file, metadata })
    }

    pub(super) fn read_small(&self) -> Option<Vec<u8>> {
        let size = self.metadata.len();
        if size > MAX_FILE {
            return None;
        }
        let mut bytes = Vec::with_capacity(size as usize);
        (&self.file).take(size + 1).read_to_end(&mut bytes).ok()?;
        (bytes.len() as u64 == size).then_some(bytes)
    }

    fn append(
        &self,
        archive: &mut tar::Builder<Vec<u8>>,
        name: &str,
        reader: impl Read,
    ) -> Option<()> {
        let mut header = tar::Header::new_ustar();
        header.set_size(self.metadata.len());
        header.set_entry_type(tar::EntryType::Regular);
        header.set_uid(0);
        header.set_gid(0);
        if name == "Dockerfile" {
            header.set_mode(0o644);
        } else {
            // Buildx's Windows fsutil makes all files executable, then masks
            // with 0755. PAX preserves the fractional Unix time visible to RUN.
            let mode = if self.metadata.permissions().readonly() {
                0o555
            } else {
                0o755
            };
            header.set_mode(mode);
            let time = self
                .metadata
                .modified()
                .ok()?
                .duration_since(UNIX_EPOCH)
                .ok()?;
            i64::try_from(time.as_nanos()).ok()?;
            header.set_mtime(time.as_secs());
            if time.subsec_nanos() != 0 {
                let stamp = format!("{}.{:09}", time.as_secs(), time.subsec_nanos());
                archive
                    .append_pax_extensions([("mtime", stamp.as_bytes())])
                    .ok()?;
            }
        }
        let mut source = reader.take(self.metadata.len());
        archive.append_data(&mut header, name, &mut source).ok()?;
        (source.limit() == 0).then_some(())
    }

    fn unchanged(&self) -> Option<()> {
        let now = self.file.metadata().ok()?;
        (now.is_file()
            && !redirected(&now)
            && now.len() == self.metadata.len()
            && now.permissions() == self.metadata.permissions()
            && now.modified().ok()? == self.metadata.modified().ok()?)
        .then_some(())
    }
}

fn exact_inventory(root: &Path, sources: &[&str]) -> Option<()> {
    let mut missing = sources.to_vec();
    missing.push("Dockerfile");
    for entry in fs::read_dir(root).ok()? {
        let name = entry.ok()?.file_name();
        let index = missing.iter().position(|&expected| name == expected)?;
        missing.swap_remove(index);
    }
    missing.is_empty().then_some(())
}

pub(super) fn pack(root: &Path, no_cache: bool) -> Option<(String, Vec<u8>)> {
    let dockerfile = Input::open(&root.join("Dockerfile"), MAX_FILE)?;
    let recipe = dockerfile.read_small()?;
    let (base, sources) = inputs(&recipe)?;
    if !no_cache && !sources.is_empty() {
        return None;
    }
    exact_inventory(root, &sources)?;
    let mut remaining = MAX_CONTEXT - dockerfile.metadata.len();
    let mut files = Vec::new();
    for source in &sources {
        let file = Input::open(&root.join(source), remaining)?;
        remaining -= file.metadata.len();
        files.push(file);
    }
    // Keep a single bounded snapshot. Stream each locked source into it
    // directly, with room for its ustar and PAX headers, padding and trailer.
    let size = (MAX_CONTEXT - remaining) as usize;
    let mut data = Vec::new();
    data.try_reserve_exact(size + (files.len() + 1) * 2048 + 1024)
        .ok()?;
    let mut archive = tar::Builder::new(data);
    dockerfile.append(&mut archive, "Dockerfile", recipe.as_slice())?;
    for (file, source) in files.iter().zip(sources.iter()) {
        file.append(&mut archive, source, &file.file)?;
    }
    // Keep every input open until the snapshot is complete. A new ignore
    // file, a changed attribute or an extra entry delegates before submission.
    exact_inventory(root, &sources)?;
    dockerfile.unchanged()?;
    for file in files.iter() {
        file.unchanged()?;
    }
    Some((base.to_owned(), archive.into_inner().ok()?))
}

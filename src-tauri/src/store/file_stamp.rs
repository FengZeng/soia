// Keep the on-disk stamp format compatible with existing download records.
pub(crate) fn file_stamp(metadata: &std::fs::Metadata) -> Option<String> {
    let modified = metadata.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    let stamp = format!("{}:{}", metadata.len(), modified.as_nanos());
    #[cfg(unix)]
    let stamp = {
        use std::os::unix::fs::MetadataExt;
        format!("{stamp}:{}:{}", metadata.dev(), metadata.ino())
    };
    Some(stamp)
}

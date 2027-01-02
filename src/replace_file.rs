//! Replaces a file in one step.

use std::fs;
use std::io::{self, Write};
use std::path::Path;

/// Writes `contents` beside `path`, then moves it into place. When anything
/// fails, the file that was at `path` is still there, whole.
pub fn replace_file(path: &Path, contents: &str) -> io::Result<()> {
    let (Some(folder), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} does not name a file", path.display()),
        ));
    };
    let draft = folder.join(format!(".{}.tmp", name.to_string_lossy()));
    let written = fs::File::create(&draft)
        .and_then(|mut file| {
            file.write_all(contents.as_bytes())?;
            // The audio may be deleted next, so the text must be on disk.
            file.sync_all()
        })
        .and_then(|()| fs::rename(&draft, path));
    written.map_err(|error| {
        let _ = fs::remove_file(&draft);
        io::Error::new(
            error.kind(),
            format!("could not write {}: {error}", path.display()),
        )
    })?;
    // The move must be on disk before the audio goes too. Some file systems
    // cannot sync a folder, and the file is already in place.
    let _ = fs::File::open(folder).and_then(|folder| folder.sync_all());
    Ok(())
}

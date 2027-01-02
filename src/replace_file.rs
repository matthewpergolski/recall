//! Writes that leave either the old file or the new one, whole.

use std::fs::{self, File, OpenOptions};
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
    File::create(&draft)
        .and_then(|mut file| {
            file.write_all(contents.as_bytes())?;
            sync(&file)
        })
        .and_then(|()| fs::rename(&draft, path))
        .map_err(|error| {
            let _ = fs::remove_file(&draft);
            io::Error::new(
                error.kind(),
                format!("could not write {}: {error}", path.display()),
            )
        })
}

/// Makes sure that a file is on disk. Some network disks refuse the strict
/// form of this on a Mac, and know only the plain one.
pub fn sync(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    unsafe extern "C" {
        fn fsync(file: std::ffi::c_int) -> std::ffi::c_int;
    }
    const REFUSED: [i32; 3] = [22, 25, 45]; // EINVAL, ENOTTY, ENOTSUP
    match file.sync_all() {
        Err(error)
            if error
                .raw_os_error()
                .is_some_and(|code| REFUSED.contains(&code)) =>
        {
            // The file is open until the call returns.
            match unsafe { fsync(file.as_raw_fd()) } {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            }
        }
        synced => synced,
    }
}

/// Writes a file that must not exist yet, and makes sure it is on disk.
pub fn write_new(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(contents)?;
    sync(&file)
}

/// Makes sure that the names in a folder are on disk.
pub fn sync_folder(folder: &Path) -> io::Result<()> {
    sync(&File::open(folder)?)
}

/// Puts `new` at `path` and the file that was there at `new`, in one step.
/// Nothing that another program saves at `path` can be lost in between. When
/// nothing was at `path`, `new` is moved there.
pub fn swap_files(new: &Path, path: &Path) -> io::Result<()> {
    loop {
        match rename_with(new, path, RENAME_SWAP) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) if has_no_such_rename(&error) => return swap_in_steps(new, path),
            swapped => return swapped,
        }
        match move_to_free_name(new, path) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            moved => return moved,
        }
    }
}

/// For disks that cannot swap, such as ExFAT. The old file is copied first. If
/// it changes before the move, this starts over.
fn swap_in_steps(new: &Path, path: &Path) -> io::Result<()> {
    let aside = new.with_extension("old");
    loop {
        let old = fs::read(path)?;
        let _ = fs::remove_file(&aside);
        write_new(&aside, &old)?;
        if fs::read(path)? == old {
            break;
        }
    }
    fs::rename(new, path)?;
    fs::rename(&aside, new)
}

/// Moves a file, and fails when the new name is taken.
pub fn move_to_free_name(from: &Path, to: &Path) -> io::Result<()> {
    match rename_with(from, to, RENAME_EXCL) {
        Err(error) if has_no_such_rename(&error) => match to.symlink_metadata() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => fs::rename(from, to),
            Err(error) => Err(error),
            Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
        },
        moved => moved,
    }
}

const RENAME_SWAP: u32 = 2;
const RENAME_EXCL: u32 = 4;

fn has_no_such_rename(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput
    )
}

#[cfg(target_os = "macos")]
fn rename_with(from: &Path, to: &Path, flags: u32) -> io::Result<()> {
    use std::ffi::{c_char, c_int, c_uint, CString};
    use std::os::unix::ffi::OsStrExt;
    unsafe extern "C" {
        fn renamex_np(from: *const c_char, to: *const c_char, flags: c_uint) -> c_int;
    }
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // Both strings live until the call returns.
    match unsafe { renamex_np(from.as_ptr(), to.as_ptr(), flags) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(not(target_os = "macos"))]
fn rename_with(_from: &Path, _to: &Path, _flags: u32) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

/// A file that macOS puts beside another one, on a disk such as ExFAT.
pub fn is_side_file(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with("._"))
}

/// A stop or a failed write at a named step, for the tests that check what is
/// left on disk. Does nothing in a release build.
pub fn step(name: &str) -> io::Result<()> {
    if cfg!(debug_assertions) {
        match std::env::var("RECALL_TEST_STEP").ok().as_deref() {
            Some(asked) if asked == format!("stop {name}") => std::process::abort(),
            Some(asked) if asked == format!("fail {name}") => {
                return Err(io::Error::other(format!("made to fail at {name}")))
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{is_side_file, move_to_free_name, swap_files, swap_in_steps};
    use std::fs;
    use std::io::ErrorKind;

    #[test]
    fn a_swap_keeps_both_files_and_a_move_takes_no_used_name() {
        let root = std::env::temp_dir().join(format!("recall-swap-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let (new, path) = (root.join("new.md"), root.join("transcript.md"));
        let read = |path| fs::read_to_string(path).unwrap();
        for swap in [swap_files, swap_in_steps] {
            fs::write(&new, "new").unwrap();
            fs::write(&path, "old").unwrap();
            swap(&new, &path).unwrap();
            assert_eq!((read(&path), read(&new)), ("new".into(), "old".into()));
            let files = fs::read_dir(&root).unwrap();
            let files = files.filter(|entry| !is_side_file(&entry.as_ref().unwrap().path()));
            assert_eq!(files.count(), 2);
        }
        let taken = move_to_free_name(&new, &path).unwrap_err();
        assert_eq!(taken.kind(), ErrorKind::AlreadyExists);
        fs::remove_file(&path).unwrap();
        swap_files(&new, &path).unwrap();
        assert_eq!(read(&path), "old");
        assert!(!new.exists());
        fs::remove_dir_all(root).unwrap();
    }
}

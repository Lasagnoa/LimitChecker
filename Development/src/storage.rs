use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use windows_sys::Win32::Storage::FileSystem::{
    GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_READ_ATTRIBUTES,
};

const DATA_DIR: &str = "LimitChecker-data";
pub const SETTINGS: &str = "settings.json";
pub const STATUS: &str = "status.json";
pub const LOG: &str = "limitchecker.log";

pub fn exe_dir() -> io::Result<PathBuf> {
    std::env::current_exe()?
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| io::Error::other("The executable has no parent directory"))
}

pub fn external_path(path: PathBuf) -> io::Result<PathBuf> {
    if path.is_absolute() {
        return Ok(path);
    }
    if matches!(
        path.components().next(),
        Some(Component::Prefix(_) | Component::RootDir) | None
    ) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Use an absolute path or a path relative to the executable",
        ));
    }
    Ok(exe_dir()?.join(path))
}

pub fn access<T>(file: &str, operation: impl FnOnce(&Path) -> io::Result<T>) -> Result<T, String> {
    let dir = exe_dir()
        .map_err(|err| {
            format!("{DATA_DIR}\\{file}: cannot locate the executable directory: {err}")
        })?
        .join(DATA_DIR);
    let path = dir.join(file);
    check_path(&dir)
        .and_then(|()| check_path(&path))
        .and_then(|()| operation(&path))
        .map_err(|err| format!("{}\n{err}", path.display()))
}

fn check_path(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 => {
            Err(io::Error::other(format!(
                "Reparse points are unsupported in the data directory: {}",
                path.display()
            )))
        }
        Ok(metadata) if metadata.is_file() => {
            let file = OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES)
                .open(path)?;
            let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
            if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
                return Err(io::Error::last_os_error());
            }
            if unsafe { info.assume_init() }.nNumberOfLinks > 1 {
                return Err(io::Error::other(
                    "Hard links are unsupported in the data directory",
                ));
            }
            Ok(())
        }
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

pub fn write_json(path: &Path, data: &[u8]) -> io::Result<()> {
    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);
    fs::create_dir_all(path.parent().unwrap())?;
    // Stage beside the destination so a concurrent reader sees a complete JSON file.
    let (temp_path, mut temp) = loop {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let temp_path = path.with_extension(format!("{}.{}.tmp", std::process::id(), id));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(file) => break (temp_path, file),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    };
    let result = temp.write_all(data).and_then(|()| temp.sync_all());
    drop(temp);
    let result = result.and_then(|()| fs::rename(&temp_path, path));
    if result.is_err() {
        let _ = fs::remove_file(temp_path);
    }
    result
}

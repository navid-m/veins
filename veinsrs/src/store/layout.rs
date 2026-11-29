use std::fs::{self, File};
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

pub fn veins_dir(root: &Path) -> PathBuf {
    root.join(".veins")
}

pub fn packs_dir(root: &Path) -> PathBuf {
    veins_dir(root).join("store").join("packs")
}

pub fn tmp_dir(root: &Path) -> PathBuf {
    veins_dir(root).join("store").join("tmp")
}

pub fn op_heads_dir(root: &Path) -> PathBuf {
    veins_dir(root).join("op-heads")
}

pub fn git_dir(root: &Path) -> PathBuf {
    veins_dir(root).join("git")
}

pub fn git_map_dir(root: &Path) -> PathBuf {
    veins_dir(root).join("git-map")
}

pub fn working_copy_dir(root: &Path) -> PathBuf {
    veins_dir(root).join("working-copy")
}

pub fn resolutions_dir(root: &Path) -> PathBuf {
    veins_dir(root).join("resolutions")
}

pub fn config_path(root: &Path) -> PathBuf {
    veins_dir(root).join("config")
}

pub fn format_path(root: &Path) -> PathBuf {
    veins_dir(root).join("format")
}

pub fn discover(start: &Path) -> Result<PathBuf> {
    let mut current = fs::canonicalize(start)?;
    loop {
        if format_path(&current).is_file() {
            return Ok(current);
        }
        match current.parent() {
            Some(parent) => current = parent.to_path_buf(),
            None => return Err(Error::new("not a veins repository")),
        }
    }
}

pub fn init(path: &Path) -> Result<PathBuf> {
    let root = if path.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        path.to_path_buf()
    };
    fs::create_dir_all(&root)?;
    let format = format_path(&root);
    let expected = b"veins-store 1";
    if format.exists() {
        let data = fs::read(&format)?;
        if data != expected {
            return Err(Error::new("unsupported repository format"));
        }
    }
    ensure_layout(&root)?;
    if !format.exists() {
        fs::write(&format, expected)?;
    }
    if !config_path(&root).exists() {
        fs::write(config_path(&root), [])?;
    }
    Ok(root)
}

fn ensure_layout(root: &Path) -> Result<()> {
    let directories = [
        veins_dir(root),
        veins_dir(root).join("store"),
        packs_dir(root),
        tmp_dir(root),
        op_heads_dir(root),
        git_map_dir(root),
        git_map_dir(root).join("raw"),
        working_copy_dir(root),
        resolutions_dir(root),
    ];
    for directory in directories {
        fs::create_dir_all(directory)?;
    }
    Ok(())
}

pub fn write_atomic(final_path: &Path, data: &[u8]) -> Result<()> {
    if let Some(parent) = final_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let parent = final_path
        .parent()
        .ok_or_else(|| Error::new("path has no parent"))?;
    let name = final_path
        .file_name()
        .ok_or_else(|| Error::new("path has no file name"))?
        .to_string_lossy();
    let temporary = parent.join(format!(".{name}.tmp"));
    {
        let mut file = File::create(&temporary)?;
        file.write_all(data)?;
    }
    sync_file(&temporary)?;
    fs::rename(&temporary, final_path)?;
    sync_directory(parent);
    Ok(())
}

fn sync_file(path: &Path) -> Result<()> {
    let file = File::open(path)?;
    if unsafe { libc::fsync(file.as_raw_fd()) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

fn sync_directory(path: &Path) {
    if let Ok(directory) = File::open(path) {
        unsafe {
            libc::fsync(directory.as_raw_fd());
        }
    }
}

pub fn read_directory(path: &Path) -> Result<Vec<Vec<u8>>> {
    use std::os::unix::ffi::OsStringExt;

    let mut names = Vec::new();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        names.push(entry.file_name().into_vec());
    }
    names.sort();
    Ok(names)
}

pub fn os_string(bytes: &[u8]) -> std::ffi::OsString {
    use std::os::unix::ffi::OsStringExt;
    std::ffi::OsString::from_vec(bytes.to_vec())
}

pub fn append_file(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(data)?;
    Ok(())
}

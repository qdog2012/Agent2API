//! 持久化容器更新。启动入口与安装器通过数据卷中的 active.json 交接。

use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use super::{compare_versions, selfupdate, UpdateError, CURRENT_VERSION};

const ACTIVE_FILE: &str = "active.json";
const RELEASE_PREFIX: &str = "release-";

#[derive(Serialize, Deserialize)]
struct ActiveRelease {
    version: String,
    directory: String,
}

fn release_root() -> PathBuf {
    crate::paths::config_dir()
        .join("container-updates")
        .join(std::env::consts::ARCH)
}

fn valid_directory(name: &str) -> bool {
    name.strip_prefix(RELEASE_PREFIX).is_some_and(|suffix| {
        suffix.len() == 6 && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

fn read_active(root: &Path) -> io::Result<Option<ActiveRelease>> {
    let file = match File::open(root.join(ACTIVE_FILE)) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let active: ActiveRelease = serde_json::from_reader(file.take(4096))?;
    if !valid_directory(&active.directory)
        || compare_versions(&active.version, CURRENT_VERSION).is_none()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "持久更新记录无效",
        ));
    }
    Ok(Some(active))
}

fn validate_release(directory: &Path) -> io::Result<()> {
    if !fs::symlink_metadata(directory)?.is_dir()
        || !fs::symlink_metadata(directory.join("ui"))?.is_dir()
        || !fs::symlink_metadata(directory.join("ui/index.html"))?.is_file()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "管理界面文件不完整",
        ));
    }
    let binary = directory.join(selfupdate::BINARY_ENTRY);
    if !fs::symlink_metadata(&binary)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "更新程序不是普通文件",
        ));
    }
    let mut header = [0u8; 20];
    File::open(&binary)?.read_exact(&mut header)?;
    let machine = u16::from_le_bytes([header[18], header[19]]);
    let expected_machine = if cfg!(target_arch = "aarch64") {
        183
    } else {
        62
    };
    if &header[..6] != b"\x7fELF\x02\x01" || machine != expected_machine {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "更新程序的格式或 CPU 架构不匹配",
        ));
    }
    // 检查数据卷的 noexec 挂载和程序权限，避免安装完成后才发现无法运行。
    let path = CString::new(binary.as_os_str().as_bytes())?;
    if unsafe { libc::access(path.as_ptr(), libc::X_OK) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// 启动镜像内的程序时，优先运行数据卷中版本更高、文件完整的程序和界面。
pub fn launch_installed() {
    if !selfupdate::supported() {
        return;
    }
    let root = release_root();
    // 已由镜像入口接管的进程使用它自己的界面目录，避免重复 exec。
    if let (Ok(exe), Ok(canonical_root)) = (std::env::current_exe(), root.canonicalize()) {
        if exe.starts_with(canonical_root) {
            return;
        }
    }
    let active = match read_active(&root) {
        Ok(Some(active)) if compare_versions(&active.version, CURRENT_VERSION) == Some(1) => active,
        Ok(_) => return,
        Err(error) => {
            eprintln!("[Update] 无法读取数据卷中的版本，使用镜像内的版本：{error}");
            return;
        }
    };
    let directory = root.join(active.directory);
    if let Err(error) = validate_release(&directory) {
        eprintln!("[Update] 数据卷中的更新无法启动，使用镜像内的版本：{error}");
        return;
    }
    let error = Command::new(directory.join(selfupdate::BINARY_ENTRY))
        .args(std::env::args_os().skip(1))
        .env("AGENT2API_UI_DIR", directory.join("ui"))
        .exec();
    eprintln!(
        "[Update] 无法启动数据卷中的 v{}，使用镜像内的版本：{error}",
        active.version
    );
}

pub(super) fn install(archive: &Path, version: &str) -> Result<(), UpdateError> {
    install_in(&release_root(), archive, version)
}

fn install_in(root: &Path, archive: &Path, version: &str) -> Result<(), UpdateError> {
    let io_error = |error| {
        UpdateError::new(format!(
            "无法安装更新到数据目录 {}：{error}",
            root.display()
        ))
    };
    fs::create_dir_all(root).map_err(io_error)?;
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(root.join("install.lock"))
        .map_err(io_error)?;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::WouldBlock {
            return Err(UpdateError::with_status(409, "数据卷中已有更新正在安装"));
        }
        return Err(io_error(error));
    }

    let previous = read_active(root).ok().flatten();
    if previous.as_ref().is_some_and(|active| {
        compare_versions(&active.version, version) == Some(1)
            && validate_release(&root.join(&active.directory)).is_ok()
    }) {
        return Err(UpdateError::with_status(
            409,
            "数据卷中已有较新的更新，请先重启容器",
        ));
    }

    let staged = tempfile::Builder::new()
        .prefix(RELEASE_PREFIX)
        .rand_bytes(6)
        .tempdir_in(root)
        .map_err(io_error)?;
    let ui = staged.path().join("ui");
    fs::create_dir(&ui).map_err(io_error)?;
    let extracted = selfupdate::extract_bundle(archive, staged.path(), Some(&ui))?;
    if !extracted.binary || !ui.join("index.html").is_file() {
        return Err(UpdateError::new("更新包不完整，缺少主程序或管理面板入口"));
    }
    fs::set_permissions(
        staged.path().join(selfupdate::BINARY_ENTRY),
        fs::Permissions::from_mode(0o755),
    )
    .map_err(io_error)?;
    validate_release(staged.path()).map_err(io_error)?;

    let active = ActiveRelease {
        version: version.to_owned(),
        directory: staged
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned(),
    };
    let mut pointer = tempfile::NamedTempFile::new_in(root).map_err(io_error)?;
    serde_json::to_writer(pointer.as_file_mut(), &active)
        .map_err(|error| io_error(error.into()))?;
    sync_release(staged.path())
        .and_then(|()| File::open(root)?.sync_all())
        .map_err(io_error)?;
    let release_directory = staged.keep();
    // 先保留完整目录，再原子切换记录。期间进程退出时，旧记录仍可用。
    if let Err(error) = pointer.as_file().sync_all().and_then(|()| {
        pointer
            .persist(root.join(ACTIVE_FILE))
            .map_err(|error| error.error)
    }) {
        let _ = fs::remove_dir_all(release_directory);
        return Err(io_error(error));
    }
    if let Err(error) = File::open(root).and_then(|directory| directory.sync_all()) {
        eprintln!("[Update] 无法同步持久更新目录：{error}");
    }

    // 保留旧记录指向的目录以及正在运行的程序，供尚未退出的进程继续提供界面。
    let running = std::env::current_exe().ok();
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_str().is_some_and(valid_directory)
                && name != active.directory.as_str()
                && previous
                    .as_ref()
                    .is_none_or(|release| name != release.directory.as_str())
                && !running.as_ref().is_some_and(|exe| {
                    entry
                        .path()
                        .canonicalize()
                        .is_ok_and(|path| exe.starts_with(path))
                })
            {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }
    Ok(())
}

fn sync_release(directory: &Path) -> io::Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            sync_release(&entry.path())?;
        } else {
            File::open(entry.path())?.sync_all()?;
        }
    }
    File::open(directory)?.sync_all()
}

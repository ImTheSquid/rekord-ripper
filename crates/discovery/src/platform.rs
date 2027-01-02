//! OS-specific primitives shared across `rekord-ripper-discovery` so the crate
//! runs cleanly on both macOS and Windows.

use anyhow::{Context, Result, anyhow, ensure};
pub(crate) use rekord_ripper::platform::{
    canonicalize_clean, hide_console_window, is_native_local_path, is_unresolvable_path_error,
    normalize_native_path, path_within, paths_match_str, safe_join_dir, safe_join_file,
    same_canonical_path, sanitize_dir_name, sanitize_file_name, strip_verbatim,
};
#[cfg(windows)]
use rekord_ripper::platform::{canonicalize_or_clean, win_extended_path_wide};
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    process::{Child, Command},
};

/// Current user's home directory (`HOME` on macOS/Unix, `USERPROFILE` on Windows).
pub(crate) fn user_home() -> Result<PathBuf> {
    let raw = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .context("Home directory unavailable")?;
    Ok(canonicalize_clean(Path::new(&raw))?)
}

/// `(volume/device, inode/file-index)` identity within the current mount session.
pub(crate) fn file_identity(path: &Path) -> io::Result<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = fs::metadata(path)?;
        Ok((m.dev(), m.ino()))
    }
    #[cfg(windows)]
    {
        let info = win_file_info(path, false)?;
        let index = ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64);
        Ok((info.dwVolumeSerialNumber as u64, index))
    }
}

/// Stable identity + size + modification timestamp string for a regular file
/// without following symlinks.
pub(crate) fn file_stamp(path: &Path) -> Result<String> {
    let m = fs::symlink_metadata(path)?;
    ensure!(m.is_file(), "Not a regular file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        #[cfg(target_os = "macos")]
        let volume = volume_uuid(path).unwrap_or_else(|| m.dev().to_string());
        #[cfg(not(target_os = "macos"))]
        let volume = m.dev().to_string();
        Ok(format!(
            "{}:{}:{}:{}:{}",
            volume,
            m.ino(),
            m.len(),
            m.mtime(),
            m.mtime_nsec()
        ))
    }
    #[cfg(windows)]
    {
        let info = win_file_info(path, true)?;
        let index = ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64);
        let size = ((info.nFileSizeHigh as u64) << 32) | (info.nFileSizeLow as u64);
        let mtime = ((info.ftLastWriteTime.dwHighDateTime as u64) << 32)
            | (info.ftLastWriteTime.dwLowDateTime as u64);
        Ok(format!(
            "{}:{}:{}:{}",
            info.dwVolumeSerialNumber, index, size, mtime
        ))
    }
}

#[cfg(target_os = "macos")]
fn volume_uuid(path: &Path) -> Option<String> {
    use objc2_foundation::{NSString, NSURL, NSURLVolumeUUIDStringKey};

    // st_dev can change after a reboot. Filesystems without UUIDs retain the
    // stricter device-number check instead of sharing a placeholder identity.
    objc2::rc::autoreleasepool(|_| {
        let url = NSURL::fileURLWithPath_isDirectory(&NSString::from_str(path.to_str()?), false);
        let mut value = None;
        unsafe { url.getResourceValue_forKey_error(&mut value, NSURLVolumeUUIDStringKey) }.ok()?;
        let value = value?.downcast::<NSString>().ok()?;
        let uuid = uuid::Uuid::parse_str(&value.to_string()).ok()?;
        (!uuid.is_nil()).then(|| uuid.to_string())
    })
}

pub(crate) fn file_stamp_matches(old: &str, current: &str) -> bool {
    old == current || legacy_file_stamp_matches(old, current)
}

pub(crate) fn legacy_file_stamp_matches(old: &str, current: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        let Some((device, old_file)) = old.split_once(':') else {
            return false;
        };
        let Some((volume, current_file)) = current.split_once(':') else {
            return false;
        };
        device.parse::<u64>().is_ok()
            && uuid::Uuid::parse_str(volume).is_ok_and(|id| !id.is_nil())
            && old_file == current_file
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (old, current);
        false
    }
}

/// Positional read that does not move the file's shared cursor.
pub(crate) fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_at(buf, offset)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        file.seek_read(buf, offset)
    }
}

/// Open a regular file for reading without following symlinks.
pub(crate) fn open_nofollow_file(path: &Path) -> Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(path)?;
        ensure!(file.metadata()?.is_file(), "Expected a text file");
        Ok(file)
    }
    #[cfg(windows)]
    {
        let meta = fs::symlink_metadata(path)?;
        ensure!(
            meta.is_file() && !meta.file_type().is_symlink(),
            "Expected a text file"
        );
        let file = fs::OpenOptions::new().read(true).open(path)?;
        ensure!(file.metadata()?.is_file(), "Expected a text file");
        Ok(file)
    }
}

#[cfg(windows)]
fn copy_dir_recursive(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if ty.is_file() {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// Atomically rename `from` to `to`, failing if `to` already exists.
/// On Windows, falls back to staging + atomic rename when moving across drives
/// (`ERROR_NOT_SAME_DEVICE`, os error 17).
pub(crate) fn rename_exclusive(from: &Path, to: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)
            .with_context(|| format!("Cannot move {} to {}", from.display(), to.display()))
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

        let move_once = |s: &Path, d: &Path| -> io::Result<()> {
            let src = win_extended_path_wide(s)?;
            let dst = win_extended_path_wide(d)?;
            // Omitting MOVEFILE_REPLACE_EXISTING fails with ERROR_ALREADY_EXISTS if `d` exists.
            let ok = unsafe { MoveFileExW(src.as_ptr(), dst.as_ptr(), 0) };
            if ok != 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        };

        if to.try_exists().unwrap_or(false) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Destination already exists",
            ))
            .with_context(|| format!("Cannot move {} to {}", from.display(), to.display()));
        }
        match move_once(from, to) {
            Ok(()) => Ok(()),
            Err(err) if err.raw_os_error() == Some(17) => {
                // ERROR_NOT_SAME_DEVICE: copy to a hidden temp path in `to`'s parent
                // then atomically move into place before removing the source.
                let parent = to.parent().context("Destination has no parent folder")?;
                let meta = fs::symlink_metadata(from)?;
                if meta.is_dir() {
                    let stage = tempfile::Builder::new()
                        .prefix(".rr-move-")
                        .tempdir_in(parent)?;
                    copy_dir_recursive(from, stage.path())?;
                    move_once(stage.path(), to).with_context(|| {
                        format!("Cannot move {} to {}", from.display(), to.display())
                    })?;
                    let _ = stage.keep();
                    let _ = fs::remove_dir_all(from);
                    Ok(())
                } else {
                    let tmp = tempfile::Builder::new()
                        .prefix(".rr-move-")
                        .tempfile_in(parent)?;
                    let tmp_path = tmp.into_temp_path();
                    fs::copy(from, &tmp_path)?;
                    move_once(&tmp_path, to).with_context(|| {
                        format!("Cannot move {} to {}", from.display(), to.display())
                    })?;
                    let _ = tmp_path.keep();
                    let _ = fs::remove_file(from);
                    Ok(())
                }
            }
            Err(err) => Err(err)
                .with_context(|| format!("Cannot move {} to {}", from.display(), to.display())),
        }
    }
}

/// Move a file or folder to the OS Trash / Recycle Bin. Never unlinks permanently.
pub(crate) fn move_to_trash(path: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        macos_trash(path).map(|_| ())
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::UI::Shell::{
            FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT,
            SHFILEOPSTRUCTW, SHFileOperationW,
        };

        // SHFileOperationW requires an absolute path (without `\\?\`) that is double-NUL terminated.
        let clean = canonicalize_or_clean(path);
        let wide: Vec<u16> = clean
            .as_os_str()
            .encode_wide()
            .chain([0u16, 0u16])
            .collect();
        let mut op: SHFILEOPSTRUCTW = unsafe { std::mem::zeroed() };
        op.wFunc = FO_DELETE;
        op.pFrom = wide.as_ptr();
        op.fFlags = (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI) as u16;
        let rc = unsafe { SHFileOperationW(&mut op) };
        ensure!(
            rc == 0 && op.fAnyOperationsAborted == 0 && !path.try_exists()?,
            "Could not move {} to Recycle Bin (code {rc})",
            path.display()
        );
        // Keep `wide` alive until SHFileOperationW completes.
        drop(wide);
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn macos_trash(path: &Path) -> Result<Option<objc2::rc::Retained<objc2_foundation::NSURL>>> {
    use objc2_foundation::{NSFileManager, NSString, NSURL};

    // Use the app process, where the selected folder's scoped access is held.
    objc2::rc::autoreleasepool(|_| {
        let path_string = path.to_str().context("Expected a UTF-8 file path")?;
        let url = NSURL::fileURLWithPath(&NSString::from_str(path_string));
        let mut resulting_url = None;
        NSFileManager::defaultManager()
            .trashItemAtURL_resultingItemURL_error(&url, Some(&mut resulting_url))
            .map_err(|error| anyhow!("Could not move {} to Trash: {error}", path.display()))?;
        ensure!(
            !path.try_exists()?,
            "The file is still at {}",
            path.display()
        );
        Ok(resulting_url)
    })
}

#[cfg(all(test, target_os = "macos"))]
mod macos_tests {
    use super::*;

    #[test]
    fn file_stamp_uses_volume_uuid_and_detects_replacement() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let original = dir.path().join("音楽.flac");
        let renamed = dir.path().join("renamed.flac");
        fs::write(&original, b"audio")?;
        let modified = fs::metadata(&original)?.modified()?;
        let stamp = file_stamp(&original)?;
        let (volume, _) = stamp.split_once(':').unwrap();
        assert!(!uuid::Uuid::parse_str(volume)?.is_nil());

        fs::rename(&original, &renamed)?;
        assert_eq!(file_stamp(&renamed)?, stamp);

        fs::write(&original, b"audio")?;
        File::open(&original)?.set_modified(modified)?;
        fs::rename(&original, &renamed)?;
        assert_ne!(file_stamp(&renamed)?, stamp);
        Ok(())
    }

    #[test]
    fn legacy_stamp_upgrade_requires_uuid_and_exact_file_metadata() {
        let current = "aabbccdd-0000-4000-8000-000000000001:42:100:200:300";
        assert!(legacy_file_stamp_matches(
            "16777229:42:100:200:300",
            current
        ));
        for old in [
            "16777229:43:100:200:300",
            "16777229:42:101:200:300",
            "16777229:42:100:201:300",
            "16777229:42:100:200:301",
            "aabbccdd-0000-4000-8000-000000000002:42:100:200:300",
            "invalid:42:100:200:300",
            "invalid",
        ] {
            assert!(!legacy_file_stamp_matches(old, current), "{old}");
        }
        assert!(!legacy_file_stamp_matches(
            "16777229:42:100:200:300",
            "16777233:42:100:200:300"
        ));
    }

    #[test]
    #[ignore = "moves a disposable file through the real macOS Trash"]
    fn native_trash_moves_a_file_and_returns_its_recoverable_location() -> Result<()> {
        let source = tempfile::Builder::new()
            .prefix("rr-native-trash-")
            .tempfile()?;
        let moved = macos_trash(source.path())?.context("Missing resulting Trash URL")?;
        assert!(!source.path().try_exists()?);
        // Remove only the disposable test file, using the returned scoped URL.
        objc2_foundation::NSFileManager::defaultManager()
            .removeItemAtURL_error(&moved)
            .map_err(|error| anyhow!("Could not clean up test file: {error}"))?;
        Ok(())
    }
}

/// Handle for terminating a spawned fetch process together with its descendants
/// (e.g. `yt-dlp` and child `ffmpeg`).
pub(crate) struct ProcessGuard {
    #[cfg(windows)]
    job: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
unsafe impl Send for ProcessGuard {}

impl ProcessGuard {
    /// Prepare `cmd` before spawning (process group on Unix, hidden console on Windows).
    pub(crate) fn prepare(cmd: &mut Command) {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        hide_console_window(cmd);
    }

    /// Attach to a freshly spawned child.
    pub(crate) fn attach(child: &Child) -> Self {
        #[cfg(unix)]
        {
            let _ = child;
            Self {}
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Foundation::CloseHandle;
            use windows_sys::Win32::System::JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            };

            let job = unsafe {
                let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if !h.is_null() {
                    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                    let _ = SetInformationJobObject(
                        h,
                        JobObjectExtendedLimitInformation,
                        (&raw const info).cast(),
                        std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                    );
                    if AssignProcessToJobObject(h, child.as_raw_handle() as _) == 0 {
                        CloseHandle(h);
                        std::ptr::null_mut()
                    } else {
                        h
                    }
                } else {
                    std::ptr::null_mut()
                }
            };
            Self { job }
        }
    }

    /// Terminate the entire process group / job tree, then reap the leader.
    pub(crate) fn kill_tree(&mut self, child: &mut Child) {
        if matches!(child.try_wait(), Ok(None)) {
            #[cfg(unix)]
            {
                use rustix::process::{Pid, Signal, kill_process_group};
                if let Some(pid) = Pid::from_raw(child.id() as i32) {
                    let _ = kill_process_group(pid, Signal::KILL);
                }
            }
            #[cfg(windows)]
            {
                use windows_sys::Win32::System::JobObjects::TerminateJobObject;
                if !self.job.is_null() {
                    unsafe {
                        let _ = TerminateJobObject(self.job, 1);
                    }
                }
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(windows)]
impl Drop for ProcessGuard {
    fn drop(&mut self) {
        if !self.job.is_null() {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.job);
            }
            self.job = std::ptr::null_mut();
        }
    }
}

/// Strictly confirm Rekordbox is not running before mutating `master.db`.
pub(crate) fn confirm_rekordbox_closed() -> Result<()> {
    rekord_ripper::db::safety_preflight(Default::default())?;
    #[cfg(target_os = "macos")]
    {
        let result = Command::new("/usr/bin/pgrep")
            .args(["-ix", "rekordbox"])
            .output()?;
        ensure!(
            result.status.code() == Some(1) && result.stderr.is_empty(),
            "Close Rekordbox before importing. Could not confirm it is closed."
        );
    }
    #[cfg(target_os = "windows")]
    {
        ensure!(
            !rekord_ripper::db::rekordbox_running(),
            "Close Rekordbox before importing."
        );
    }
    Ok(())
}

#[cfg(windows)]
fn win_file_info(
    path: &Path,
    no_follow: bool,
) -> io::Result<windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
    };

    let flags = FILE_FLAG_BACKUP_SEMANTICS
        | if no_follow {
            FILE_FLAG_OPEN_REPARSE_POINT
        } else {
            0
        };
    // Open through `std::fs::OpenOptions` instead of raw `CreateFileW` so Rust's
    // stdlib applies `\\?\` verbatim prefixing for long paths (> MAX_PATH / 260
    // chars), matching `fs::read_dir` and `fs::metadata`.
    let file = fs::OpenOptions::new()
        .access_mode(0)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(flags)
        .open(path)?;
    unsafe {
        let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
        if GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(info)
        }
    }
}

/// Map anyhow error for convenience in tests or helpers if needed.
#[allow(dead_code)]
fn _keep_anyhow() -> Result<()> {
    Err(anyhow!("unused"))
}

/// Cross-platform test helper commands (`true`, `sleep`, and failing stderr script).
#[cfg(test)]
pub(crate) mod test_cmd {
    use std::process::Command;

    pub(crate) fn succeed() -> Command {
        #[cfg(unix)]
        {
            Command::new("/usr/bin/true")
        }
        #[cfg(windows)]
        {
            let mut c = Command::new("cmd");
            c.args(["/C", "exit", "0"]);
            c
        }
    }

    pub(crate) fn sleep_60() -> Command {
        #[cfg(unix)]
        {
            let mut c = Command::new("/bin/sleep");
            c.arg("60");
            c
        }
        #[cfg(windows)]
        {
            let mut c = Command::new("powershell");
            c.args(["-NoProfile", "-Command", "Start-Sleep -Seconds 60"]);
            c
        }
    }

    pub(crate) fn fail_with_stderr(line: &str) -> Command {
        #[cfg(unix)]
        {
            let mut c = Command::new("/bin/sh");
            c.args(["-c", &format!("echo '{line}' >&2; exit 1")]);
            c
        }
        #[cfg(windows)]
        {
            // Write raw UTF-8 bytes directly so Unicode characters (e.g. em-dash `—`)
            // are never mangled by Windows OEM codepage 437.
            let hex: String = line.as_bytes().iter().map(|b| format!("{b},")).collect();
            let script = format!(
                "$b=[byte[]]@({hex}10);$s=[Console]::OpenStandardError();$s.Write($b,0,$b.Length);$s.Flush();exit 1"
            );
            let mut c = Command::new("powershell");
            c.args(["-NoProfile", "-Command", &script]);
            c
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn windows_identity_stamp_and_rename_handle_paths_over_max_path() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut dir = root.path().to_path_buf();
        for i in 0..6 {
            dir = dir.join(format!(
                "very-long-album-folder-segment-{i}-with-extra-padding"
            ));
        }
        fs::create_dir_all(&dir)?;
        let src = dir.join("01 - Artist - Long Track Title (Extended Club Mix).flac");
        let dst = dir.join("02 - Artist - Renamed Track Title (Extended Club Mix).flac");
        assert!(
            src.to_string_lossy().len() > 260,
            "expected > MAX_PATH, got {}",
            src.display()
        );
        fs::write(&src, b"audio")?;

        let id = file_identity(&src)?;
        let stamp = file_stamp(&src)?;
        assert!(!stamp.is_empty());

        rename_exclusive(&src, &dst)?;
        assert!(!src.try_exists()?);
        assert_eq!(file_identity(&dst)?, id);
        assert_eq!(file_stamp(&dst)?, stamp);
        Ok(())
    }
}

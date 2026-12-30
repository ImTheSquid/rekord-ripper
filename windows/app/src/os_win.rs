//! Native Windows OS integrations: file/folder pickers (`IFileOpenDialog`),
//! Reveal in Explorer (`SHOpenFolderAndSelectItems`), Recycle Bin
//! (`SHFileOperationW`), Clipboard, `ShellExecuteW`, and Velopack auto-updates.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FOS_ALLOWMULTISELECT,
    FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, FileOpenDialog,
    IFileOpenDialog, ILCreateFromPathW, ILFree, SHFILEOPSTRUCTW, SHFileOperationW,
    SHOpenFolderAndSelectItems, SIGDN_FILESYSPATH, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::PCWSTR;

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(Some(0)).collect()
}

/// Open a file, folder, or URL with the default Windows handler (`ShellExecuteW`).
pub fn open_with_default_app(target: &str) -> Result<()> {
    let op = to_wide_null(OsStr::new("open"));
    let file = to_wide_null(OsStr::new(target));
    let rc = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(op.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    }
    .0 as usize;
    if rc > 32 {
        Ok(())
    } else {
        bail!("ShellExecuteW failed for `{target}` (code {rc})")
    }
}

/// Open Windows Explorer and highlight `path` (`SHOpenFolderAndSelectItems`).
pub fn reveal_in_explorer(path: &Path) -> Result<()> {
    let abs = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let raw = abs.to_string_lossy();
    let clean = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let wide = to_wide_null(OsStr::new(clean));
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let pidl = ILCreateFromPathW(PCWSTR(wide.as_ptr()));
        if pidl.is_null() {
            // Fall back to opening the parent folder.
            if let Some(parent) = Path::new(clean).parent() {
                return open_with_default_app(&parent.to_string_lossy());
            }
            bail!("Could not resolve Explorer item for {}", path.display());
        }
        let hr = SHOpenFolderAndSelectItems(pidl, None, 0);
        ILFree(Some(pidl));
        hr.context("SHOpenFolderAndSelectItems")?;
    }
    Ok(())
}

/// Move a file or directory to the Windows Recycle Bin (`SHFileOperationW`).
pub fn move_to_recycle_bin(path: &Path) -> Result<()> {
    let abs = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let raw = abs.to_string_lossy();
    let clean = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let wide: Vec<u16> = OsStr::new(clean)
        .encode_wide()
        .chain([0u16, 0u16])
        .collect();
    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(wide.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI).0 as u16,
        ..Default::default()
    };
    let rc = unsafe { SHFileOperationW(&mut op) };
    drop(wide);
    if rc == 0 && !op.fAnyOperationsAborted.as_bool() && !path.exists() {
        Ok(())
    } else {
        bail!("Could not move {} to Recycle Bin (code {rc})", path.display())
    }
}

/// Copy UTF-8 text to the Windows clipboard (`CF_UNICODETEXT`).
pub fn set_clipboard_text(text: &str) -> Result<()> {
    let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    let byte_len = wide.len() * std::mem::size_of::<u16>();
    unsafe {
        OpenClipboard(None).context("OpenClipboard")?;
        let _ = EmptyClipboard();
        let hmem: HGLOBAL = match GlobalAlloc(GMEM_MOVEABLE, byte_len) {
            Ok(h) => h,
            Err(e) => {
                let _ = CloseClipboard();
                return Err(e.into());
            }
        };
        let ptr = GlobalLock(hmem);
        if ptr.is_null() {
            let _ = GlobalFree(Some(hmem));
            let _ = CloseClipboard();
            bail!("GlobalLock failed");
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr.cast::<u16>(), wide.len());
        let _ = GlobalUnlock(hmem);
        if SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(hmem.0))).is_err() {
            let _ = GlobalFree(Some(hmem));
            let _ = CloseClipboard();
            bail!("SetClipboardData failed");
        }
        let _ = CloseClipboard();
    }
    Ok(())
}

/// Native Windows folder picker (`IFileOpenDialog` with `FOS_PICKFOLDERS`).
pub fn pick_folder(owner: Option<HWND>, title: &str) -> Result<Option<PathBuf>> {
    pick_dialog(owner, title, true, &[])
}

/// Native Windows file picker (`IFileOpenDialog`) with `(label, pattern)` filters.
pub fn pick_file(
    owner: Option<HWND>,
    title: &str,
    filters: &[(&str, &str)],
) -> Result<Option<PathBuf>> {
    pick_dialog(owner, title, false, filters)
}

/// Native Windows multi-file picker (`IFileOpenDialog` with `FOS_ALLOWMULTISELECT`).
pub fn pick_files(
    owner: Option<HWND>,
    title: &str,
    filters: &[(&str, &str)],
) -> Result<Vec<PathBuf>> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        let title_w = to_wide_null(OsStr::new(title));
        dialog.SetTitle(PCWSTR(title_w.as_ptr()))?;

        let mut opts = dialog.GetOptions()?;
        opts |= FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST | FOS_FILEMUSTEXIST | FOS_ALLOWMULTISELECT;
        dialog.SetOptions(opts)?;

        let wide_filters: Vec<(Vec<u16>, Vec<u16>)> = filters
            .iter()
            .map(|(n, s)| (to_wide_null(OsStr::new(n)), to_wide_null(OsStr::new(s))))
            .collect();
        if !wide_filters.is_empty() {
            let specs: Vec<COMDLG_FILTERSPEC> = wide_filters
                .iter()
                .map(|(n, s)| COMDLG_FILTERSPEC {
                    pszName: PCWSTR(n.as_ptr()),
                    pszSpec: PCWSTR(s.as_ptr()),
                })
                .collect();
            dialog.SetFileTypes(&specs)?;
        }

        if dialog.Show(owner).is_err() {
            return Ok(Vec::new());
        }
        let items = dialog.GetResults()?;
        let count = items.GetCount()?;
        let mut out = Vec::with_capacity(count as usize);
        for i in 0..count {
            let item = items.GetItemAt(i)?;
            let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH)?;
            let path_str = pwstr.to_string().map_err(|e| anyhow!("{e}"))?;
            CoTaskMemFree(Some(pwstr.0.cast()));
            out.push(PathBuf::from(path_str));
        }
        Ok(out)
    }
}

fn pick_dialog(
    owner: Option<HWND>,
    title: &str,
    folders_only: bool,
    filters: &[(&str, &str)],
) -> Result<Option<PathBuf>> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        let title_w = to_wide_null(OsStr::new(title));
        dialog.SetTitle(PCWSTR(title_w.as_ptr()))?;

        let mut opts = dialog.GetOptions()?;
        opts |= FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST;
        if folders_only {
            opts |= FOS_PICKFOLDERS;
        } else {
            opts |= FOS_FILEMUSTEXIST;
        }
        dialog.SetOptions(opts)?;

        let wide_filters: Vec<(Vec<u16>, Vec<u16>)> = filters
            .iter()
            .map(|(n, s)| (to_wide_null(OsStr::new(n)), to_wide_null(OsStr::new(s))))
            .collect();
        if !wide_filters.is_empty() {
            let specs: Vec<COMDLG_FILTERSPEC> = wide_filters
                .iter()
                .map(|(n, s)| COMDLG_FILTERSPEC {
                    pszName: PCWSTR(n.as_ptr()),
                    pszSpec: PCWSTR(s.as_ptr()),
                })
                .collect();
            dialog.SetFileTypes(&specs)?;
        }

        if dialog.Show(owner).is_err() {
            // User cancelled dialog (HRESULT_FROM_WIN32(ERROR_CANCELLED)).
            return Ok(None);
        }
        let item = dialog.GetResult()?;
        let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH)?;
        let path_str = pwstr.to_string().map_err(|e| anyhow!("{e}"))?;
        CoTaskMemFree(Some(pwstr.0.cast()));
        Ok(Some(PathBuf::from(path_str)))
    }
}

/// Velopack auto-updater wrapper (Sparkle equivalent on Windows).
///
/// Uses GitHub Releases (`Alluja-LLC/rekord-ripper`) by default so installed
/// Setup.exe builds receive automatic delta & full updates per channel
/// (`win-x64` / `win-arm64`) without hitting an external feed server.
/// Set `REKORD_RIPPER_UPDATE_URL` to override with a static HTTP feed URL for
/// local or staging tests.
#[derive(Clone)]
pub struct Updater {
    repo_url: String,
    http_override: Option<String>,
    explicit_channel: Option<String>,
}

pub enum UpdateEvent {
    UpToDate {
        interactive: bool,
    },
    Available {
        version: String,
        notes: String,
        info: Box<velopack::UpdateInfo>,
    },
    DownloadProgress {
        version: String,
        percent: i16,
    },
    Restarting {
        version: String,
    },
    Unavailable {
        reason: String,
        interactive: bool,
    },
    Error {
        detail: String,
        interactive: bool,
    },
}

impl Updater {
    pub const REPO_URL: &'static str = "https://github.com/Alluja-LLC/rekord-ripper";
    pub const RELEASES_URL: &'static str = "https://github.com/Alluja-LLC/rekord-ripper/releases/latest";

    pub fn new() -> Self {
        let http_override = std::env::var("REKORD_RIPPER_UPDATE_URL")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let explicit_channel = std::env::var("REKORD_RIPPER_UPDATE_CHANNEL")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        Self {
            repo_url: Self::REPO_URL.to_owned(),
            http_override,
            explicit_channel,
        }
    }

    pub fn current_version(&self) -> &'static str {
        env!("CARGO_PKG_VERSION")
    }

    /// Initialize Velopack lifecycle hooks; MUST be called first in `main()`.
    pub fn init_velopack_hooks() {
        velopack::VelopackApp::build().run();
    }

    fn build_manager(&self) -> std::result::Result<velopack::UpdateManager, velopack::Error> {
        let opts = self.explicit_channel.as_ref().map(|ch| velopack::UpdateOptions {
            ExplicitChannel: Some(ch.clone()),
            ..Default::default()
        });
        if let Some(ref url) = self.http_override {
            let source = velopack::sources::HttpSource::new(url);
            velopack::UpdateManager::new(source, opts, None)
        } else {
            let source = velopack::sources::GithubSource::new(&self.repo_url, None, false);
            velopack::UpdateManager::new(source, opts, None)
        }
    }

    /// Spawn a background check for updates and send the result over `tx`.
    pub fn start_check(&self, interactive: bool, tx: std::sync::mpsc::Sender<UpdateEvent>) {
        let me = self.clone();
        std::thread::spawn(move || {
            let um = match me.build_manager() {
                Ok(m) => m,
                Err(e) => {
                    let msg = e.to_string();
                    let friendly = if msg.to_ascii_lowercase().contains("not installed")
                        || msg.to_ascii_lowercase().contains("locate")
                    {
                        "Self-updates are available in the installed Setup.exe build. Portable and development builds can update from GitHub Releases.".to_owned()
                    } else {
                        msg
                    };
                    let _ = tx.send(UpdateEvent::Unavailable {
                        reason: friendly,
                        interactive,
                    });
                    return;
                }
            };
            match um.check_for_updates() {
                Ok(velopack::UpdateCheck::NoUpdateAvailable)
                | Ok(velopack::UpdateCheck::RemoteIsEmpty) => {
                    let _ = tx.send(UpdateEvent::UpToDate { interactive });
                }
                Ok(velopack::UpdateCheck::UpdateAvailable(info)) => {
                    let version = info.TargetFullRelease.Version.clone();
                    let notes = info.TargetFullRelease.NotesMarkdown.trim().to_owned();
                    let _ = tx.send(UpdateEvent::Available {
                        version,
                        notes,
                        info,
                    });
                }
                Err(e) => {
                    let _ = tx.send(UpdateEvent::Error {
                        detail: e.to_string(),
                        interactive,
                    });
                }
            }
        });
    }

    /// Spawn a background download + restart into `info`, reporting progress on `tx`.
    pub fn start_download_and_apply(
        &self,
        info: velopack::UpdateInfo,
        tx: std::sync::mpsc::Sender<UpdateEvent>,
    ) {
        let me = self.clone();
        std::thread::spawn(move || {
            let version = info.TargetFullRelease.Version.clone();
            let um = match me.build_manager() {
                Ok(m) => m,
                Err(e) => {
                    let _ = tx.send(UpdateEvent::Error {
                        detail: format!("Update manager unavailable: {e}"),
                        interactive: true,
                    });
                    return;
                }
            };
            let (ptx, prx) = std::sync::mpsc::channel::<i16>();
            let tx_prog = tx.clone();
            let ver_prog = version.clone();
            let prog_thread = std::thread::spawn(move || {
                let mut last = -1;
                while let Ok(p) = prx.recv() {
                    if p != last {
                        last = p;
                        let _ = tx_prog.send(UpdateEvent::DownloadProgress {
                            version: ver_prog.clone(),
                            percent: p.clamp(0, 100),
                        });
                    }
                }
            });
            let dl = um.download_updates(&info, Some(ptx));
            let _ = prog_thread.join();
            if let Err(e) = dl {
                let _ = tx.send(UpdateEvent::Error {
                    detail: format!("Download failed: {e}"),
                    interactive: true,
                });
                return;
            }
            let _ = tx.send(UpdateEvent::Restarting {
                version: version.clone(),
            });
            if let Err(e) = um.apply_updates_and_restart(&info.TargetFullRelease) {
                let _ = tx.send(UpdateEvent::Error {
                    detail: format!("Apply failed: {e}"),
                    interactive: true,
                });
            }
        });
    }
}

impl Default for Updater {
    fn default() -> Self {
        Self::new()
    }
}

/// Post a non-blocking Windows notification when the app is in the background
/// and a confirmation or cover-art review is waiting for user attention.
pub fn notify_if_inactive(title: &str, body: &str) {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId,
    };
    let fg = unsafe { GetForegroundWindow() };
    if !fg.0.is_null() {
        let mut fg_pid = 0u32;
        unsafe { GetWindowThreadProcessId(fg, Some(&mut fg_pid)) };
        if fg_pid == std::process::id() {
            return;
        }
    }
    // Use WinRT ToastNotification via PowerShell in a detached hidden process
    // (no extra WinRT metadata crate needed, works cleanly in both portable and Velopack installs).
    let title_esc = title.replace('&', "&amp;").replace('<', "&lt;").replace('\'', "''");
    let body_esc = body.replace('&', "&amp;").replace('<', "&lt;").replace('\'', "''");
    let script = format!(
        "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] > $null; \
         [Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] > $null; \
         $xml = New-Object Windows.Data.Xml.Dom.XmlDocument; \
         $xml.LoadXml('<toast><visual><binding template=\"ToastGeneric\"><text>{title_esc}</text><text>{body_esc}</text></binding></visual></toast>'); \
         $toast = [Windows.UI.Notifications.ToastNotification]::new($xml); \
         [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('RekordRipper').Show($toast)"
    );
    std::thread::spawn(move || {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &script])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
    });
}

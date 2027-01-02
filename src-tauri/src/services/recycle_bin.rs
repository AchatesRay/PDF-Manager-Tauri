//! Windows 系统回收站封装。
//!
//! 目录删除要求「进入回收站而非永久删除」：这里直接调用 Shell 的
//! `SHFileOperationW(FO_DELETE + FOF_ALLOWUNDO)` 将文件/目录移入系统回收站，
//! 并在调用前校验目标位于本地固定磁盘（网络位置、可移动磁盘等不支持回收站，
//! 直接返回错误而不是退化为永久删除）。

use std::path::{Path, PathBuf};

/// 将指定文件或目录移入 Windows 系统回收站。
///
/// - 路径不存在时视为成功（无需移动）。
/// - 回收站不可用、被占用或 Shell 返回错误时返回 `Err`，调用方不得继续清理数据库。
#[cfg(windows)]
pub fn recycle_path(path: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;

    let path = to_absolute_path(path)?;

    if !path.exists() {
        return Ok(());
    }

    ensure_recycle_supported(&path)?;

    // SHFileOperationW 要求 pFrom 以「双 NUL」结尾。
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    wide.push(0);

    #[repr(C)]
    struct ShFileOperationW {
        hwnd: *mut core::ffi::c_void,
        w_func: u32,
        p_from: *const u16,
        p_to: *mut u16,
        f_flags: u16,
        f_any_operations_aborted: i32,
        h_name_mappings: *mut core::ffi::c_void,
        lpsz_progress_title: *const u16,
    }

    #[link(name = "shell32")]
    extern "system" {
        fn SHFileOperationW(lp_file_op: *mut ShFileOperationW) -> i32;
    }

    const FO_DELETE: u32 = 3;
    const FOF_SILENT: u16 = 0x0004;
    const FOF_NOCONFIRMATION: u16 = 0x0010;
    const FOF_ALLOWUNDO: u16 = 0x0040;
    const FOF_NOERRORUI: u16 = 0x0400;
    // 回收站不可用、将退化为永久删除时让系统给出警告，而不是静默永久删除。
    const FOF_WANTNUKEWARNING: u16 = 0x4000;

    let mut op = ShFileOperationW {
        hwnd: std::ptr::null_mut(),
        w_func: FO_DELETE,
        p_from: wide.as_ptr(),
        p_to: std::ptr::null_mut(),
        f_flags: FOF_ALLOWUNDO
            | FOF_NOCONFIRMATION
            | FOF_SILENT
            | FOF_NOERRORUI
            | FOF_WANTNUKEWARNING,
        f_any_operations_aborted: 0,
        h_name_mappings: std::ptr::null_mut(),
        lpsz_progress_title: std::ptr::null(),
    };

    let ret = unsafe { SHFileOperationW(&mut op) };
    if ret != 0 {
        return Err(format!("系统回收站操作失败（错误码 0x{:X}）", ret));
    }
    if op.f_any_operations_aborted != 0 {
        return Err("已取消移入回收站".to_string());
    }
    if path.exists() {
        return Err("移入回收站后原路径仍然存在".to_string());
    }

    Ok(())
}

#[cfg(windows)]
fn ensure_recycle_supported(path: &Path) -> Result<(), String> {
    use std::path::{Component, Prefix};

    let prefix = match path.components().next() {
        Some(Component::Prefix(p)) => p.kind(),
        _ => return Err("目标路径不是绝对路径，无法移入系统回收站".to_string()),
    };

    let root_wide: Vec<u16> = match prefix {
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
            let drive = (letter as char).to_ascii_uppercase();
            format!("{}:\\", drive)
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect()
        }
        _ => {
            return Err(
                "该目录位于网络位置或非本地磁盘，系统回收站不可用，未执行删除".to_string(),
            )
        }
    };

    #[link(name = "kernel32")]
    extern "system" {
        fn GetDriveTypeW(lp_root_path_name: *const u16) -> u32;
    }

    const DRIVE_FIXED: u32 = 3;
    let drive_type = unsafe { GetDriveTypeW(root_wide.as_ptr()) };
    if drive_type != DRIVE_FIXED {
        return Err(
            "该目录所在磁盘不支持系统回收站（可能是可移动磁盘或网络位置），未执行删除"
                .to_string(),
        );
    }

    Ok(())
}

/// 非 Windows 平台没有系统回收站；返回明确错误，避免退化为永久删除。
#[cfg(not(windows))]
pub fn recycle_path(_path: &Path) -> Result<(), String> {
    Err("当前系统不支持 Windows 回收站，未执行删除".to_string())
}

/// 构造传给 Shell 的绝对路径（供测试与调试）。
#[allow(dead_code)]
pub fn to_absolute_path(path: &Path) -> Result<PathBuf, String> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(|e| format!("无法解析相对路径: {}", e))
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn absolute_path_is_preserved() {
        let p = PathBuf::from(r"D:\data\pdfs\demo");
        assert_eq!(to_absolute_path(&p).unwrap(), p);
    }

    #[test]
    fn network_unc_path_is_rejected_for_recycle() {
        let p = PathBuf::from(r"\\server\share\pdfs\demo");
        let err = ensure_recycle_supported(&p).unwrap_err();
        assert!(err.contains("系统回收站不可用"));
    }
}

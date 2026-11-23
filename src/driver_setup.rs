//! 无驱动时的傻瓜式引导安装：
//! 检测不到 Interception 驱动时弹窗询问，确认后把内嵌的安装器释放到临时目录，
//! 以 runas 提权运行 `install-interception /install`，完成后提示重启。
//!
//! 安装器自身内嵌了 Oblita 签名的 keyboard.sys/mouse.sys（仓库 Interception 目录里
//! 没有独立的 .sys 文件），会替换系统键盘/鼠标类驱动，因此**必须重启**才生效。
//! 已装驱动的机器能正常打开设备、不会走到这里；"已安装但未重启"的机器会再次
//! 进到这里，重跑安装器会因原驱动文件被占用而失败，弹窗文案需覆盖该情况。

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
use windows::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, IDYES, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK, MB_YESNO,
    MESSAGEBOX_STYLE, SW_SHOWNORMAL,
};

/// Interception 官方命令行安装器（内嵌驱动文件），随 nuna 一起分发，
/// 使"nuna.exe + interception.dll"两个文件即可完成全部安装。
static INSTALLER: &[u8] =
    include_bytes!("../Interception/command line installer/install-interception.exe");

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn msg_box(text: &str, title: &str, flags: MESSAGEBOX_STYLE) -> i32 {
    let (text, title) = (wide(text), wide(title));
    unsafe {
        MessageBoxW(
            None,
            PCWSTR::from_raw(text.as_ptr()),
            PCWSTR::from_raw(title.as_ptr()),
            flags,
        )
        .0 as i32
    }
}

/// 拦截线程发现驱动不可用时的统一入口：引导安装后退出进程（无论成败都不继续运行）。
pub fn offer_install_and_exit() -> ! {
    let install = msg_box(
        "未检测到 Interception 驱动（若此前刚安装过，直接重启电脑即可生效）。\n\n\
         是否现在安装？需要管理员权限（UAC），安装完成后需重启电脑。",
        "nuna 需要安装键盘驱动",
        MB_YESNO | MB_ICONQUESTION,
    ) == IDYES.0 as i32;

    if !install {
        manual_hint_and_exit();
    }

    match run_installer_elevated() {
        InstallerOutcome::Success => {
            let _ = msg_box(
                "驱动安装成功！请重启电脑，重启后 nuna 即可正常使用。",
                "nuna",
                MB_OK | MB_ICONINFORMATION,
            );
            std::process::exit(0);
        }
        InstallerOutcome::Cancelled => {
            // 用户在 UAC 弹窗点了"否"，回到引导起点而不是直接放弃
            offer_install_and_exit();
        }
        InstallerOutcome::Failed(reason) => {
            let _ = msg_box(
                &format!(
                    "驱动安装失败：{reason}\n\n\
                     若此前已安装过驱动，直接重启电脑即可；\
                     也可手动运行随附的 Interception 安装器排查。"
                ),
                "nuna",
                MB_OK | MB_ICONERROR,
            );
            std::process::exit(1);
        }
    }
}

fn manual_hint_and_exit() -> ! {
    let _ = msg_box(
        "未安装驱动，nuna 无法工作。\n\n\
         手动安装：管理员命令行运行\n\
         Interception\\command line installer\\install-interception.exe /install\n\
         然后重启电脑。也可重新运行 nuna 按引导安装。",
        "nuna",
        MB_OK | MB_ICONERROR,
    );
    std::process::exit(1);
}

enum InstallerOutcome {
    Success,
    /// 用户在 UAC 确认框点了"否"（ERROR_CANCELLED）
    Cancelled,
    Failed(String),
}

/// 释放内嵌安装器到临时目录并以管理员权限运行 `/install`，阻塞等待退出码。
fn run_installer_elevated() -> InstallerOutcome {
    // 写临时目录不需要提权；真正需要管理员的复制驱动文件由安装器进程自己完成
    let dir = std::env::temp_dir().join("nuna-driver-setup");
    let exe = dir.join("install-interception.exe");
    if let Err(e) = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&exe, INSTALLER)) {
        return InstallerOutcome::Failed(format!("释放安装器失败: {e}"));
    }

    let verb = wide("runas");
    let file = wide(exe.to_string_lossy().as_ref());
    let params = wide("/install");
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: PCWSTR::from_raw(verb.as_ptr()),
        lpFile: PCWSTR::from_raw(file.as_ptr()),
        lpParameters: PCWSTR::from_raw(params.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };

    // 拒绝 UAC 时返回 ERROR_CANCELLED(1223)
    if let Err(e) = unsafe { ShellExecuteExW(&mut info) } {
        return if e.code().0 == 1223 {
            InstallerOutcome::Cancelled
        } else {
            InstallerOutcome::Failed(format!("无法启动安装器: {e}"))
        };
    }

    // SEE_MASK_NOCLOSEPROCESS：安装器是普通 exe，hProcess 正常都会拿到
    let process = info.hProcess;
    if process.is_invalid() {
        return InstallerOutcome::Success;
    }

    let wait = unsafe { WaitForSingleObject(process, 0xFFFFFFFFu32) }; // INFINITE
    let mut exit_code: u32 = 1;
    let _ = unsafe { GetExitCodeProcess(process, &mut exit_code) };
    let _ = unsafe { CloseHandle(process) };

    if wait != WAIT_OBJECT_0 || exit_code != 0 {
        return InstallerOutcome::Failed(format!("安装器退出码 {exit_code}"));
    }
    InstallerOutcome::Success
}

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
    // SAFETY: UTF-16 缓冲区以 NUL 结尾（wide() 保证），且在调用期间保持存活
    unsafe {
        MessageBoxW(
            None,
            PCWSTR::from_raw(text.as_ptr()),
            PCWSTR::from_raw(title.as_ptr()),
            flags,
        )
        .0
    }
}

/// 托盘菜单「安装全场景驱动」入口（独立线程运行，不退出进程）。
/// v0.1.2 起驱动是可选增强：安装并重启后自动进入驱动模式，
/// 远程桌面/UU远程、管理员权限窗口等钩子覆盖不到的场景恢复映射能力。
/// 当前钩子模式可正常使用，安装与否不影响本次会话。
pub fn install_flow() {
    let install = msg_box(
        "安装 Interception 键盘驱动，升级到「驱动模式（全场景）」？\n\n\
         · 当前钩子模式：免驱动即用，但远程桌面/UU远程、管理员权限\n\
           窗口内的按键映射不生效\n\
         · 驱动模式：拦截与注入在驱动层，上述场景同样生效\n\n\
         需要管理员权限（UAC），安装后需重启电脑。",
        "nuna 安装全场景驱动",
        MB_YESNO | MB_ICONQUESTION,
    ) == IDYES.0;

    if !install {
        return;
    }

    match run_installer_elevated() {
        InstallerOutcome::Success => {
            // 防呆：安装器会同时写入键盘+鼠标两个类过滤器，而鼠标侧
            // mouse.sys 正是 v0.1.0「USB 鼠标热插拔后失灵」的元凶；
            // nuna 只订阅键盘事件——装完立即修剪鼠标侧，键盘驱动保留
            let trim_note = match crate::cleanup::trim_mouse_filter_elevated() {
                crate::cleanup::ElevatedResult::ExitCode(0) => {
                    "已自动修剪鼠标侧过滤器（防 USB 鼠标热插拔失灵，\n键盘驱动不受影响）。"
                        .to_string()
                }
                crate::cleanup::ElevatedResult::ExitCode(2) => {
                    "鼠标侧本就没有过滤器，无需修剪。".to_string()
                }
                crate::cleanup::ElevatedResult::ExitCode(_) => {
                    "鼠标侧过滤器修剪未完成（退出码异常）。\n\
                     若之后遇到 USB 鼠标热插拔失灵：双击随包的\n\
                     script\\cleanup-interception.bat 后重启即可。"
                        .to_string()
                }
                crate::cleanup::ElevatedResult::Cancelled => {
                    "跳过了鼠标侧过滤器的修剪（你取消了第二次 UAC）。\n\
                     若之后遇到 USB 鼠标热插拔失灵：双击随包的\n\
                     script\\cleanup-interception.bat 后重启即可。"
                        .to_string()
                }
                crate::cleanup::ElevatedResult::Failed(e) => {
                    format!(
                        "鼠标侧过滤器修剪失败：{e}\n\
                         若之后遇到 USB 鼠标热插拔失灵：双击随包的\n\
                         script\\cleanup-interception.bat 后重启即可。"
                    )
                }
            };
            let _ = msg_box(
                &format!(
                    "驱动安装成功！重启电脑后 nuna 将自动切换到驱动模式（全场景）。\n\
                     {trim_note}\n\n\
                     如需回到免驱动的钩子模式：托盘菜单「清理驱动残留」即可。"
                ),
                "nuna",
                MB_OK | MB_ICONINFORMATION,
            );
        }
        InstallerOutcome::Cancelled => {
            // 用户在 UAC 弹窗点了"否"，安静放弃
            log::info!("[驱动安装] 用户取消了提权");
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
        }
    }
}

enum InstallerOutcome {
    Success,
    /// 用户在 UAC `确认框点了"否"（ERROR_CANCELLED`）
    Cancelled,
    Failed(String),
}

/// 释放内嵌安装器到临时目录并以管理员权限运行 `/install`，阻塞等待退出码。
fn run_installer_elevated() -> InstallerOutcome {
    // 写临时目录不需要提权；真正需要管理员的复制驱动文件由安装器进程自己完成
    let dir = std::env::temp_dir().join("nuna-driver-setup");
    let exe = dir.join("install-interception.exe");
    if let Err(e) = std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&exe, INSTALLER)) {
        return InstallerOutcome::Failed(format!("释放安装器失败: {e}"));
    }

    let verb = wide("runas");
    let file = wide(exe.to_string_lossy().as_ref());
    let params = wide("/install");
    let mut info = SHELLEXECUTEINFOW {
        cbSize: u32::try_from(std::mem::size_of::<SHELLEXECUTEINFOW>())
            .expect("SHELLEXECUTEINFOW 大小必在 u32 范围内"),
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: PCWSTR::from_raw(verb.as_ptr()),
        lpFile: PCWSTR::from_raw(file.as_ptr()),
        lpParameters: PCWSTR::from_raw(params.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };

    // SAFETY: info 为本线程栈上的合法结构体，三个字符串缓冲区在调用期间保持存活；
    // 拒绝 UAC 时返回 ERROR_CANCELLED(1223)
    if let Err(e) = unsafe { ShellExecuteExW(&raw mut info) } {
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

    // SAFETY: hProcess 由 ShellExecuteExW 返回且未被关闭（SEE_MASK_NOCLOSEPROCESS）；
    // 安装器只复制驱动文件后即退出，等待不会长期阻塞。u32::MAX 即 INFINITE
    let wait = unsafe { WaitForSingleObject(process, u32::MAX) };
    let mut exit_code: u32 = 1;
    // SAFETY: process 句柄有效且尚未关闭
    let _ = unsafe { GetExitCodeProcess(process, &raw mut exit_code) };
    // SAFETY: 最后一次使用该句柄，关闭后不再访问
    let _ = unsafe { CloseHandle(process) };

    if wait != WAIT_OBJECT_0 || exit_code != 0 {
        return InstallerOutcome::Failed(format!("安装器退出码 {exit_code}"));
    }
    InstallerOutcome::Success
}

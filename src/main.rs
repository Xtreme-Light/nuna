#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! nuna：CapsLock 组合键增强工具（双模式输入引擎）。
//!
//! - **驱动模式**：检测到 Interception 驱动时自动启用。拦截与注入都在键盘
//!   驱动层，对系统而言与真实硬件按键无差别——远程桌面/UU远程、管理员权限
//!   窗口等场景也能映射（需要 interception.dll 同目录）。
//! - **钩子模式**（`默认）：WH_KEYBOARD_LL` + SendInput，免驱动、免管理员、
//!   解压即用。局限见 `engine::llhook` 模块注释。
//!
//! 映射表可通过托盘菜单"按键配置"窗口按按键采集（类似 SharpKeys），保存到
//! exe 同目录的 config.json 并即时生效；无配置文件时使用内置默认映射。
//! 注入采用"按下/抬起严格配对"的方式（引擎模块），避免本机或云桌面/远程桌面
//! 这类只透传按键流的会话出现按键卡住（影子按键）的问题。

// 导入模块
mod autostart;
mod cleanup;
mod config_ui;
mod driver_setup;
mod engine;
mod keys;
mod mapping;
mod tray;
mod update;

// 导入所需的外部库和模块
use crate::mapping::KeyMapping;
use crate::tray::init_tray;
use anyhow::Result;
use crossbeam_channel::unbounded;
use kanata_interception::Interception;
use log::LevelFilter;
use simplelog::{ColorChoice, CombinedLogger, ConfigBuilder, TermLogger, TerminalMode};
use single_instance::SingleInstance;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use windows::core::PCWSTR;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    VK_DELETE, VK_DOWN, VK_END, VK_HOME, VK_INSERT, VK_LCONTROL, VK_LEFT,
    VK_LMENU, VK_LSHIFT, VK_LWIN, VK_NEXT, VK_PRIOR, VK_RCONTROL, VK_RIGHT, VK_RMENU, VK_RSHIFT,
    VK_RWIN, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};

/// 全局共享状态：输入后端线程、托盘、配置窗口三者之间的通信载体
pub struct AppShared {
    /// 当前生效的映射表（配置窗口保存后更新，后端线程每个按键事件读取）
    pub mappings: Mutex<Vec<KeyMapping>>,
    /// `CapsLock` 单击行为（内置映射项，按键配置窗口下拉框可改）
    pub tap_action: Mutex<mapping::TapAction>,
    /// 生效键盘（仅驱动模式有效）：Interception 硬件 ID 列表，空 = 全部键盘。
    /// 变更后需重启 nuna 生效（驱动后端在启动时构建拦截选择集）
    pub keyboards: Mutex<Vec<String>>,
    /// 采集模式：开启后后端只记录按下的组合并上报，不下发任何按键
    pub capture_on: AtomicBool,
    /// 采集结果通道（后端线程 -> 配置窗口）
    pub capture_tx: crossbeam_channel::Sender<mapping::CaptureMsg>,
    pub capture_rx: crossbeam_channel::Receiver<mapping::CaptureMsg>,
    /// 配置窗口是否已打开（避免重复开窗）
    pub ui_open: AtomicBool,
}

/// 输入后端句柄：main 结束时通知对应线程收尾
enum Backend {
    /// Interception 驱动模式（线程内轮询 `exit_rx` 退出）
    Interception {
        handle: std::thread::JoinHandle<()>,
    },
    /// LLHOOK `钩子模式（WM_QUIT` 通知线程 id 退出）
    Llhook {
        tid: u32,
        handle: std::thread::JoinHandle<()>,
    },
}

impl Backend {
    /// 通知后端线程收尾（抬掉仍按着的注入键、卸载钩子/停止拦截）并等待退出
    fn shutdown(self) {
        match self {
            // Interception 线程通过 exit_rx 轮询退出；drop exit_tx 也能唤醒
            Backend::Interception { handle } => {
                if handle.join().is_err() {
                    log::error!("驱动后端线程结束异常");
                }
            }
            Backend::Llhook { tid, handle } => engine::llhook::shutdown(tid, handle),
        }
    }
}

/// 程序入口函数
fn main() -> Result<()> {
    // 无控制台的 GUI 程序：任何 panic 都弹窗展示，而不是无声退出只剩退出码
    std::panic::set_hook(Box::new(|info: &std::panic::PanicHookInfo<'_>| {
        fatal_dialog("nuna 发生内部错误", &info.to_string());
    }));

    // 清理子进程：必须在单实例检查之前拦截——托盘点「清理驱动残留」时，
    // 本进程会以管理员身份带此参数重启自身，提权副本不应撞上单实例锁。
    // --mouse-only：只修剪鼠标侧过滤器（驱动安装后的自动防呆）
    if std::env::args().any(|a| a == "--cleanup-driver") {
        let mouse_only = std::env::args().any(|a| a == "--mouse-only");
        cleanup::run_standalone_child(if mouse_only {
            cleanup::CleanupScope::MouseOnly
        } else {
            cleanup::CleanupScope::Both
        });
    }

    let instance = SingleInstance::new("nuna.exe")?;
    if !instance.is_single() {
        fatal_dialog("nuna", "已有实例正在运行，请勿重复启动。");
        return Err(anyhow::anyhow!("已有单例正在执行，请勿重复启动"));
    }

    init_log();

    log::info!("程序启动中...");

    // 加载键位映射配置（无文件时使用默认）
    let (mappings, tap_action, keyboards, warn) = mapping::load_config();
    if let Some(w) = warn {
        log::warn!("{w}");
        fatal_dialog("nuna 配置文件异常", &w);
    }
    log::info!(
        "已加载 {} 条按键映射，Caps 单击行为: {}，生效键盘: {}",
        mappings.len(),
        tap_action.display(),
        if keyboards.is_empty() {
            "全部".to_string()
        } else {
            format!("{} 个指定设备（驱动模式）", keyboards.len())
        }
    );

    let (capture_tx, capture_rx) = unbounded();
    let shared = Arc::new(AppShared {
        mappings: Mutex::new(mappings),
        tap_action: Mutex::new(tap_action),
        keyboards: Mutex::new(keyboards),
        capture_on: AtomicBool::new(false),
        capture_tx,
        capture_rx,
        ui_open: AtomicBool::new(false),
    });

    // 后端选择：驱动优先（全场景），无驱动静默回落钩子模式（免安装即用）。
    // 想升级到驱动模式的用户从托盘菜单「安装全场景驱动」引导安装
    let (exit_tx, exit_rx) = unbounded::<()>();
    let backend = select_and_spawn_backend(&shared, exit_rx)?;

    // --test-capture 自测模式：不开托盘，直接打开配置窗口并自动进入
    // 原始键位采集，供 scripts/smoke-capture.sh 注入按键做端到端断言
    if std::env::args().any(|a| a == "--test-capture") {
        log::info!("[自测] --test-capture 模式启动");
        config_ui::open(Arc::clone(&shared), config_ui::OpenMode::AutoCaptureSrc);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while std::time::Instant::now() < deadline && shared.ui_open.load(std::sync::atomic::Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        backend.shutdown();
        return Ok(());
    }

    // 启动后静默自动检查更新（仅发现新版本才弹窗，失败只记日志）
    update::spawn_auto_check();

    // 初始化系统托盘（主线程阻塞在事件循环，直到用户点退出）。
    // 无论托盘正常返回还是初始化失败，都先收尾后端线程再退出
    let tray_result = init_tray(exit_tx, shared);
    backend.shutdown();
    match tray_result {
        Ok(()) => {
            log::info!("系统托盘退出，nuna 已退出");
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// 当前后端是否为驱动模式（启动时由 `select_and_spawn_backend` 探测写入；
/// 驱动安装需重启才会切换，运行期不变——托盘/配置窗口的状态标识读它）
static DRIVER_MODE: AtomicBool = AtomicBool::new(false);

pub fn driver_mode_active() -> bool {
    DRIVER_MODE.load(Ordering::Relaxed)
}

/// 探测并启动输入后端：驱动可用走驱动模式，否则回落 LLHOOK。
/// `exit_rx` 供驱动模式线程轮询退出信号（托盘点退出时发送）
fn select_and_spawn_backend(
    shared: &Arc<AppShared>,
    exit_rx: crossbeam_channel::Receiver<()>,
) -> Result<Backend> {
    // 探测驱动是否可用（设备可打开）。此探测句柄随后 drop，
    // 真正的驱动上下文由后端线程重新创建
    if Interception::new().is_some() {
        log::info!("检测到 Interception 驱动，使用驱动模式（全场景）");
        DRIVER_MODE.store(true, Ordering::Relaxed);
        let thread_shared = Arc::clone(shared);
        let handle = std::thread::spawn(move || {
            if let Err(e) = engine::interception::run(&exit_rx, &thread_shared) {
                log::error!("驱动后端线程出错: {e}");
                fatal_dialog("nuna 运行出错", &format!("{e:#}"));
            }
        });
        return Ok(Backend::Interception { handle });
    }

    log::info!("未检测到 Interception 驱动，使用钩子模式（免驱动，远程/管理员窗口场景受限）");
    let (tid, handle) = engine::llhook::spawn(Arc::clone(shared))?;
    Ok(Backend::Llhook { tid, handle })
}

fn init_log() {
    // 配置日志系统
    // 尝试将日志时间设置为本地时间，若失败则输出警告
    let mut log_config = ConfigBuilder::new();
    if let Err(e) = log_config.set_time_offset_to_local() {
        eprintln!("警告: 无法进行日期本地化: {e:?}");
    }

    // 初始化组合日志器，使用终端日志输出
    CombinedLogger::init(vec![TermLogger::new(
        LevelFilter::Info,   // 日志级别为 Info
        log_config.build(),  // 使用上述配置
        TerminalMode::Mixed, // 混合模式（ stdout 和 stderr）
        ColorChoice::Auto,   // 自动选择颜色（根据终端支持情况）
    )])
    .expect("日志初始化失败");
    log::info!("日志初始化成功");
}

/// 无控制台的 GUI 程序，致命错误必须弹窗告知用户，
/// 否则 panic/abort 只会留下一个无意义的退出码
pub(crate) fn fatal_dialog(title: &str, text: &str) {
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }
    let title = wide(title);
    let text = wide(text);
    // SAFETY: UTF-16 缓冲区以 NUL 结尾（wide() 保证），且在调用期间保持存活
    unsafe {
        MessageBoxW(
            None,
            PCWSTR::from_raw(text.as_ptr()),
            PCWSTR::from_raw(title.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
}

/// 启动时清一遍"曾被按下"粘滞位：对方向/编辑键与全部修饰键各调用一次
/// GetAsyncKeyState，让随后的释放检测只反映当前真实按下的键
static CLEARED_WEIRD: std::sync::Once = std::sync::Once::new();

pub fn init_keyboard_state() {
    CLEARED_WEIRD.call_once(|| {
        let weird = [
            VK_HOME,
            VK_END,
            VK_PRIOR,
            VK_NEXT,
            VK_INSERT,
            VK_DELETE,
            VK_LEFT,
            VK_RIGHT,
            VK_UP,
            VK_DOWN,
            VK_LCONTROL,
            VK_RCONTROL,
            VK_LSHIFT,
            VK_RSHIFT,
            VK_LMENU,
            VK_RMENU, // Alt
            VK_LWIN,
            VK_RWIN, // Win
        ];
        for &vk in &weird {
            // SAFETY: 无副作用参数，仅读取异步键态并清粘滞位
            unsafe {
                windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(i32::from(vk.0));
            }
        }
    });
}

/// 自上次调用本函数以来，系统层面是否出现过键盘（不含鼠标）按键活动。
/// 利用 `GetAsyncKeyState` 的"曾被按下"粘滞位（读取即清除、全键扫描不可提前退出），
/// 供 LLHOOK 看门狗对照钩子事件计数，判定钩子是否被摘除/挤吞（失明）
pub fn had_keyboard_activity() -> bool {
    // 鼠标键 VK 0x01-0x07 走鼠标钩子链，与本键盘钩子无关，排除以免误报
    const MOUSE: [u16; 6] = [0x01, 0x02, 0x04, 0x05, 0x06, 0x07];
    let mut activity = false;
    for code in 1u16..=255u16 {
        if MOUSE.contains(&code) {
            continue;
        }
        // SAFETY: 无副作用参数，仅读取异步键态并清粘滞位
        let state = unsafe {
            windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(i32::from(code))
        };
        if state & 1 != 0 {
            activity = true;
        }
    }
    activity
}

/// 当前是否有键盘按键（不含鼠标）处于按住状态（看门狗失明检测的可靠信号：
/// MSB 实时位可靠，粘滞位可能被其他消费者清掉）。采集/组合键场景下用户会
/// 按住按键超过看门狗周期，足以被 1 秒采样捕捉
pub fn any_key_down() -> bool {
    const MOUSE: [u16; 6] = [0x01, 0x02, 0x04, 0x05, 0x06, 0x07];
    for code in 1u16..=255u16 {
        if MOUSE.contains(&code) {
            continue;
        }
        // SAFETY: 无副作用参数，仅读取异步键态
        let state = unsafe {
            windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(i32::from(code))
        };
        if state < 0 {
            return true;
        }
    }
    false
}

/// 检查当前是否所有按键都处于释放状态（启动 armed 门控用）
pub fn are_all_keys_released() -> bool {
    const WEIRD: [u16; 18] = [
        0x21,
        0x22,
        0x23,
        0x24, // Prior, Next, End, Home
        0x25,
        0x26,
        0x27,
        0x28, // Left, Up, Right, Down
        0x2D,
        0x2E, // Insert, Delete
        VK_LCONTROL.0,
        VK_RCONTROL.0,
        VK_LSHIFT.0,
        VK_RSHIFT.0,
        VK_LMENU.0,
        VK_RMENU.0,
        VK_LWIN.0,
        VK_RWIN.0,
    ];

    for code in 1u16..=255u16 {
        // SAFETY: 无副作用参数，仅读取异步键态
        let state =
            unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(i32::from(code)) };
        let pressed = if WEIRD.contains(&code) {
            (state & 1) != 0 // "was pressed" 粘滞位
        } else {
            state < 0 // 常规键：当前是否按下
        };
        if pressed {
            return false;
        }
    }
    true
}


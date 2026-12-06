//! `WH_KEYBOARD_LL` 低级键盘钩子后端：免驱动、免管理员，解压即用（v0.1.2 起的默认后端）。
//!
//! 局限（驱动模式存在的理由）：钩子与 `SendInput` 注入都在用户层——
//! 焦点在管理员权限窗口时收不到按键（UIPI），远程桌面/UU远程等场景的
//! 采集路径也可能绕过钩子或过滤注入事件。
//!
//! 结构对齐 kanata 的 LLHOOK 后端：钩子回调只做决策 + 通道发送（低级钩子
//! 回调必须尽快返回，系统对慢钩子有超时旁路惩罚），SendInput 注入由独立
//! 线程完成。VK 码经 `MapVirtualKeyW(MAPVK_VK_TO_VSC)` 转为扫描码后进入
//! 共享引擎，注入用 `KEYEVENTF_SCANCODE（保持与引擎/配置的扫描码语义一致`）。

use std::cell::Cell;
use std::sync::Arc;

use super::Engine;
use crate::AppShared;
use crate::mapping::KeyEvent;
use crossbeam_channel::{Receiver, Sender, unbounded};
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MAPVK_VK_TO_VSC, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, PostThreadMessageW, SetWindowsHookExW, HC_ACTION, HHOOK,
    KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_INJECTED, LLKHF_UP, MSG, WH_KEYBOARD_LL, WM_KEYDOWN,
    WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

/// 钩子回调可见的每线程状态：共享引擎 + 输出通道。
/// 回调在本线程消息泵里被调度；注入事件在 `hook_proc` 里已被过滤，不会重入
struct HookCtx {
    shared: Arc<AppShared>,
    engine: Engine,
    out_tx: Sender<Vec<KeyEvent>>,
    /// 启动后首次观测到「所有键已释放」才接管事件流，
    /// 避免接管到半截的按键流导致配对错乱（等价于驱动后端的启动等待）
    armed: bool,
}

thread_local! {
    static HOOK_CTX: Cell<Option<HookCtx>> = const { Cell::new(None) };
}

/// `WH_KEYBOARD_LL` 回调（WinAPI 签名）。返回非 0 表示吞掉该事件。
///
/// 参数含义见 <https://learn.microsoft.com/windows/win32/winmsg/lowlevelkeyboardproc>
#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    reason = "Win32 回调 ABI 的宽度转换：wParam 承载 WM_* 常量、vkCode 值域 0..=255，值域均由系统约定保证"
)]
unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: HC_ACTION 时系统保证 lParam 指向有效的 KBDLLHOOKSTRUCT；
    // 该结构体在回调返回前一直有效（不越出本次调用使用）
    let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };

    // SendInput 注入的事件会再次进入本钩子：必须直接放行，否则无限递归。
    // code != HC_ACTION 的事件按约定必须原样转发。
    if code != HC_ACTION as i32 || kb.flags.contains(LLKHF_INJECTED) {
        // SAFETY: 参数原样按值转发给钩子链下一环，无所有权/别名问题
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    // 只处理键盘按下/抬起（含系统键 Alt 组合），其余消息转发
    match wparam.0 as u32 {
        WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {}
        _ => {
            // SAFETY: 参数原样按值转发给钩子链下一环
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        }
    }

    // VK -> 扫描码（扩展标志直接取自钩子结构体的 LLKHF_EXTENDED 位）
    // SAFETY: 无副作用参数，仅查询静态映射表
    let scancode = unsafe { MapVirtualKeyW(kb.vkCode, MAPVK_VK_TO_VSC) } as u16;
    if scancode == 0 {
        // 无对应扫描码的键（罕见）：不接管，交还系统
        // SAFETY: 参数原样按值转发给钩子链下一环
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }
    let ev = KeyEvent {
        code: scancode,
        ext: kb.flags.contains(LLKHF_EXTENDED),
        up: kb.flags.contains(LLKHF_UP),
    };

    let mut handled = false;
    // 取出 ctx 调用后放回。注入事件已被上面过滤，回调不可能重入；
    // 取出失败只可能是编程错误
    HOOK_CTX.with(|cell| {
        let mut ctx = cell.take().expect("no recurse");
        if !ctx.armed {
            // 启动阶段：观测到所有键释放之前一律放行，避免接管半截按键流
            if crate::are_all_keys_released() {
                ctx.armed = true;
                log::info!("所有按键均已释放，映射逻辑开始接管");
            } else {
                cell.set(Some(ctx));
                return;
            }
        }
        let mut out = Vec::new();
        handled = ctx.engine.handle(ev, &ctx.shared, &mut out);
        if !out.is_empty() {
            // 注入线程存活期覆盖本线程（见 hook_thread），发送不会悬垂
            let _ = ctx.out_tx.send(out);
        }
        cell.set(Some(ctx));
    });

    if handled {
        LRESULT(1)
    } else {
        // SAFETY: 参数原样按值转发给钩子链下一环
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }
}

/// RAII 钩子句柄：drop 时卸载低级键盘钩子
struct KeyboardHook {
    handle: HHOOK,
}

impl KeyboardHook {
    /// 在当前线程安装 `WH_KEYBOARD_LL` 全局钩子。
    /// 注意：必须在调用前先把上下文放入 `HOOK_CTX（低级钩子回调依赖本线程泵消息`）。
    fn install() -> windows::core::Result<Self> {
        // SAFETY: 本线程将立即进入消息泵（见 hook_thread），满足低级钩子对安装
        // 线程泵消息的要求；句柄由 Self 持有并在 drop 时卸载
        let handle = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), None, 0)? };
        Ok(Self { handle })
    }
}

impl Drop for KeyboardHook {
    fn drop(&mut self) {
        // SAFETY: handle 来自 SetWindowsHookExW 且未被卸载过（RAII 保证只 drop 一次）
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::UnhookWindowsHookEx(self.handle);
        }
    }
}

/// LLHOOK 后端主线程体：安装钩子 + 跑消息泵，直到主线程投递 `WM_QUIT`。
/// 钩子线程 id 经 `ready_tx` 回报给主线程（退出通知用）。
fn hook_thread(
    ready_tx: &Sender<Result<u32, String>>,
    shared: Arc<AppShared>,
) -> anyhow::Result<()> {
    // 启动阶段先清一遍"曾被按下"粘滞位，让 armed 检测只反映当前真实按下的键
    crate::init_keyboard_state();

    // 钩子回调 -> 注入线程的输出通道。不在回调里直接 SendInput：
    // 低级钩子回调必须尽快返回，注入统一交给独立线程
    let (out_tx, out_rx) = unbounded::<Vec<KeyEvent>>();
    let injector = std::thread::spawn(move || {
        for batch in &out_rx {
            send_events(&batch);
        }
        log::info!("注入线程退出");
    });

    // 先注册上下文再装钩子：钩子装好的瞬间回调必须已就位
    HOOK_CTX.with(|c| {
        c.set(Some(HookCtx {
            shared,
            engine: Engine::new(),
            out_tx,
            armed: false,
        }));
    });
    let hook = match KeyboardHook::install() {
        Ok(h) => h,
        Err(e) => {
            let msg = format!("安装低级键盘钩子失败: {e}");
            let _ = ready_tx.send(Err(msg.clone()));
            HOOK_CTX.with(std::cell::Cell::take);
            return Err(anyhow::anyhow!(msg));
        }
    };

    // SAFETY: 无参数，仅返回当前线程 id
    let tid = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
    if ready_tx.send(Ok(tid)).is_err() {
        // 主线程已提前退出：直接清理
        drop(hook);
        HOOK_CTX.with(std::cell::Cell::take);
        return Ok(());
    }
    log::info!("LLHOOK 已安装（线程 {tid}），开始监听键盘事件...");

    // 消息泵：低级钩子的回调经由本线程的 GetMessageW 循环被调度。
    // 返回 0（WM_QUIT）或 -1（错误）都退出
    let mut msg = MSG::default();
    loop {
        // SAFETY: msg 为本线程栈上的合法 MSG，GetMessageW 仅写入该结构体
        let r = unsafe { GetMessageW(&raw mut msg, None, 0, 0) };
        if r.0 == 0 || r.0 == -1 {
            break;
        }
    }

    // 退出前抬掉所有仍按下的注入键（Sender 随 ctx drop 关闭，注入线程随之退出）
    HOOK_CTX.with(|c| {
        if let Some(mut ctx) = c.take() {
            let mut out = Vec::new();
            ctx.engine.release_all(&mut out);
            let _ = ctx.out_tx.send(out);
        }
    });
    drop(hook); // 卸载钩子
    let _ = injector.join();
    log::info!("键盘钩子线程退出");
    Ok(())
}

/// 用 `SendInput` 以扫描码注入一批事件。
/// 注入事件自带 `LLKHF_INJECTED` `标志，hook_proc` 会直接放行，不会递归。
fn send_events(events: &[KeyEvent]) {
    let inputs: Vec<INPUT> = events.iter().copied().map(to_input).collect();
    let cb_size = i32::try_from(std::mem::size_of::<INPUT>()).expect("INPUT 结构体大小必在 i32 范围内");
    // SAFETY: inputs 为合法 INPUT 切片；cbSize 为单个结构体大小（SendInput 约定）；
    // 注入事件带 LLKHF_INJECTED 标志，hook_proc 会放行，不会重入
    let sent = unsafe { SendInput(&inputs, cb_size) };
    let sent_len = usize::try_from(sent).expect("u32 必可放入 usize（x64 目标）");
    if sent_len != inputs.len() {
        log::error!("SendInput 部分失败: 期望注入 {} 个事件，实际 {}", inputs.len(), sent);
    }
}

/// 单个 `KeyEvent` -> `SendInput` 键盘结构（扫描码模式 + 扩展/抬起标志）
fn to_input(e: KeyEvent) -> INPUT {
    let mut flags = KEYEVENTF_SCANCODE;
    if e.ext {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if e.up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: e.code,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// 启动 LLHOOK 后端：拉起钩子线程并等待其回报线程 id。
/// 返回 (线程 id, JoinHandle)，主线程退出时用 [`shutdown`] 通知收尾。
pub type SpawnedHook = (u32, std::thread::JoinHandle<()>);

pub fn spawn(shared: Arc<AppShared>) -> anyhow::Result<SpawnedHook> {
    type ReadyChannel = (Sender<Result<u32, String>>, Receiver<Result<u32, String>>);
    let (ready_tx, ready_rx): ReadyChannel = unbounded();
    let handle = std::thread::spawn(move || {
        if let Err(e) = hook_thread(&ready_tx, shared) {
            log::error!("键盘钩子线程出错: {e}");
            crate::fatal_dialog("nuna 运行出错", &format!("{e:#}"));
        }
    });
    match ready_rx.recv() {
        Ok(Ok(tid)) => Ok((tid, handle)),
        Ok(Err(msg)) => Err(anyhow::anyhow!(msg)),
        Err(_) => Err(anyhow::anyhow!("键盘钩子线程未能启动")),
    }
}

/// 通知钩子线程收尾（抬掉仍按着的注入键、卸载钩子）并等待退出。
/// `WM_QUIT` 特殊：即使钩子线程还没进入消息泵，也会让其 `GetMessageW` 立即返回 0
pub fn shutdown(tid: u32, handle: std::thread::JoinHandle<()>) {
    // SAFETY: PostThreadMessageW 参数均为按值传递的 POD；tid 来自钩子线程回报，
    // 线程此时仍在消息泵中，目标有效
    unsafe {
        let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
    }
    if handle.join().is_err() {
        log::error!("键盘钩子线程结束异常");
    }
}

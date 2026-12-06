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
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU32, AtomicUsize, Ordering};
use std::time::Instant;

use super::Engine;
use crate::AppShared;
use crate::mapping::KeyEvent;
use crossbeam_channel::{Receiver, Sender, unbounded};
use windows::core::{PCWSTR, w};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MAPVK_VK_TO_VSC, VIRTUAL_KEY, VK_CAPITAL,
};
use windows::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, RIDEV_INPUTSINK, RID_INPUT, RIM_TYPEKEYBOARD,
    RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, HRAWINPUT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DispatchMessageW, GetMessageW, KillTimer, PeekMessageW,
    PM_REMOVE, PostThreadMessageW, SetTimer, SetWindowsHookExW, HC_ACTION, HHOOK, HWND_MESSAGE,
    KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_INJECTED, LLKHF_UP, MSG, WINDOW_EX_STYLE, WINDOW_STYLE,
    WH_KEYBOARD_LL, WM_APP, WM_INPUT, WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
    WM_TIMER,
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

/// 排障期诊断计数（v0.1.2「钩子失明」定位）：事件到达数 / 注入直通数 / armed 状态。
/// 钩子回调写入、消息泵心跳读取，用于区分三类问题——
/// 钩子被系统旁路（计数冻结）、输入被远控软件注入（注入数增长）、引擎未接到事件
static EVENTS_SEEN: AtomicUsize = AtomicUsize::new(0);
static EVENTS_INJECTED: AtomicUsize = AtomicUsize::new(0);
static ARMED: AtomicBool = AtomicBool::new(false);
/// 看门狗自愈次数（钩子被摘除/挤吞后重装）
static HOOK_REINSTALLED: AtomicUsize = AtomicUsize::new(0);
/// 看门狗是否声明过失明（有过活动但钩子无事件）。LL 恢复事件后的第一个
/// 回调会消费此标记并重置引擎修饰键状态——失明期间的按下/抬起可能缺失，
/// 残留的"按住"位会把后续按键全部误判为组合（Caps 卡住、空格变退格）
static BLINDNESS_DECLARED: AtomicBool = AtomicBool::new(false);
/// 钩子线程最近一次收到 LL 回调的进程内毫秒时间戳。
/// 原始输入回退用它判定失明：超过 [`RAW_FALLBACK_AFTER_MS`] 无回调视为失明
static LAST_LL_EVENT_MS: AtomicU64 = AtomicU64::new(0);
/// LL 回调静默多久后启用原始输入回退喂引擎（仅采集）
const RAW_FALLBACK_AFTER_MS: u64 = 250;

/// `RAWKEYBOARD.Flags` 位标志（windows crate 未导出常量，按 SDK 值定义）：
/// BREAK=抬起、E0=扩展键前缀
const RI_KEY_BREAK: u16 = 0x0001;
const RI_KEY_E0: u16 = 0x0002;

/// 进程内单调毫秒时钟（原子时间戳用）
fn now_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    u64::try_from(START.get_or_init(Instant::now).elapsed().as_millis())
        .expect("进程存活毫秒数必在 u64 范围内")
}

/// 配置窗口线程的采集转发通道：LL 钩子失明期键盘消息仍在流入拥有焦点的
/// 配置窗口，由窗口线程（`WH_KEYBOARD` 线程域钩）把按键转给钩子线程的引擎。
/// `SharpKeys` 同思路——采集走焦点窗口自身消息，不依赖全局钩子。
/// 与 LL 路径天然互斥：LL 健康时采集期按键被吞（消息不进窗口，转发静默）
static CAPTURE_RELAY_TX: OnceLock<Sender<KeyEvent>> = OnceLock::new();
static CAPTURE_RELAY_RX: OnceLock<Receiver<KeyEvent>> = OnceLock::new();
/// 钩子线程 id（转发后 `PostThreadMessageW` 唤醒消息泵用）
static HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);

/// 配置窗口线程调用：把窗口键盘消息转成的事件送进引擎（仅采集期应调用）
pub fn relay_capture_event(ev: KeyEvent) {
    if let Some(tx) = CAPTURE_RELAY_TX.get() {
        let _ = tx.send(ev);
    }
    let tid = HOOK_THREAD_ID.load(Ordering::Relaxed);
    if tid != 0 {
        // SAFETY: tid 来自钩子线程回报，调用方（配置窗口）存续期内引擎必在运行；
        // WM_APP 为线程消息，仅用于唤醒泵，无窗口目标
        unsafe {
            let _ = PostThreadMessageW(tid, WM_APP, WPARAM(0), LPARAM(0));
        }
    }
}

/// 心跳定时器间隔：钩子线程消息泵定期输出一次诊断统计
const HEARTBEAT_INTERVAL_MS: u32 = 15_000;
/// 看门狗定时器间隔：每秒对照「系统按键活动 vs 钩子事件计数」检测失明
const WATCHDOG_INTERVAL_MS: u32 = 1_000;
/// 连续多少个看门狗周期「有活动但计数不涨」才判定失明并重装（降低误报）
const WATCHDOG_BLIND_TICKS: u32 = 2;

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

    // 排障期诊断（v0.1.2）：无论后续走向先记录事件到达。前 8 个事件与
    // 所有 CapsLock 按键打点——Caps 是映射/采集的核心键，正常情况必被吞掉，
    // 它出现在直通路径上即暴露「钩子未收到 / 事件带注入标志」两类问题
    if code == HC_ACTION as i32 {
        let seen = EVENTS_SEEN.fetch_add(1, Ordering::Relaxed) + 1;
        LAST_LL_EVENT_MS.store(now_ms(), Ordering::Relaxed);
        let injected = kb.flags.contains(LLKHF_INJECTED);
        if injected {
            let n = EVENTS_INJECTED.fetch_add(1, Ordering::Relaxed) + 1;
            if n <= 20 {
                log::info!("[钩子诊断] 注入事件直通 #{n} vk={:#04x} flags={:#x}", kb.vkCode, kb.flags.0);
            }
        }
        if seen <= 8 || kb.vkCode == u32::from(VK_CAPITAL.0) {
            log::info!(
                "[钩子诊断] 事件 #{seen} vk={:#04x} injected={injected} flags={:#x}",
                kb.vkCode,
                kb.flags.0
            );
        }
    }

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
                ARMED.store(true, Ordering::Relaxed);
                log::info!("所有按键均已释放，映射逻辑开始接管");
            } else {
                cell.set(Some(ctx));
                return;
            }
        }
        let mut out = Vec::new();
        // 失明恢复：看门狗声明过失明后，恢复的第一个真实事件先重建修饰键状态
        if BLINDNESS_DECLARED.swap(false, Ordering::Relaxed) {
            ctx.engine.reset_mods();
        }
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

impl KeyboardHook {
    /// 重装钩子：看门狗判定失明后调用，卸旧装新夺回钩子链最前位置。
    /// 必须先卸载再安装——若先装新的会出现双钩子并存，同一事件被引擎处理两次
    fn reinstall(&mut self) -> windows::core::Result<()> {
        let old = std::mem::take(&mut self.handle);
        // SAFETY: old 来自 SetWindowsHookExW 且已从字段取出（Drop 不会重复卸载）；
        // 钩子可能已被系统移除，卸载失败忽略
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::UnhookWindowsHookEx(old);
        }
        // SAFETY: 同 install：本线程正处于消息泵中，满足低级钩子对泵消息的要求
        self.handle = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), None, 0)? };
        Ok(())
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
    // shared_pump 供消息泵在 HOOK_CTX 之外读 capture_on（原始输入回退的门控）
    let shared_pump = Arc::clone(&shared);
    HOOK_CTX.with(|c| {
        c.set(Some(HookCtx {
            shared,
            engine: Engine::new(),
            out_tx,
            armed: false,
        }));
    });
    let mut hook = match KeyboardHook::install() {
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
    HOOK_THREAD_ID.store(tid, Ordering::Relaxed);
    if ready_tx.send(Ok(tid)).is_err() {
        // 主线程已提前退出：直接清理
        drop(hook);
        HOOK_CTX.with(std::cell::Cell::take);
        return Ok(());
    }
    log::info!("LLHOOK 已安装（线程 {tid}），开始监听键盘事件...");

    // SAFETY: 无窗口定时器投递到本线程队列。注意 hwnd 为 NULL 时系统会忽略
    //传入的 id 自行分配，必须用返回值匹配 WM_TIMER 的 wParam（v0.1.2 排障教训：
    // match 固定常量导致定时器消息全部被吞、看门狗哑掉）
    let heartbeat_timer = unsafe { SetTimer(None, 0, HEARTBEAT_INTERVAL_MS, None) };
    // SAFETY: 同上，看门狗每秒滴答一次
    let watchdog_timer = unsafe { SetTimer(None, 0, WATCHDOG_INTERVAL_MS, None) };
    if heartbeat_timer == 0 || watchdog_timer == 0 {
        log::error!("启动钩子诊断定时器失败（心跳 {} / 看门狗 {}）", heartbeat_timer != 0, watchdog_timer != 0);
    }

    // 原始输入观察窗：LL 硬失明期间的采集回退通道
    let raw_hwnd = create_raw_input_window();
    LAST_LL_EVENT_MS.store(now_ms(), Ordering::Relaxed);

    // 接管前等待所有键释放（对齐驱动后端的启动语义）。
    // 等待期间必须持续泵消息：低级钩子回调经由本线程的取消息调度，
    // 光睡不泵会让系统按 LowLevelHooksTimeout 反复超时，累积多次后
    // 钩子会被静默旁路甚至摘除（v0.1.2「钩子失明」的头号嫌疑）。
    // 轮询扫描本身会清除"曾被按下"粘滞位——否则首个真实按键会因启动前
    // 的历史按键粘滞位被 armed 门控误判牺牲（透传 Caps → 误切大写锁定）
    log::info!("等待所有的键释放");
    let mut msg = MSG::default();
    let mut quit_during_wait = false;
    while !crate::are_all_keys_released() {
        // SAFETY: msg 为本线程栈上合法 MSG，PeekMessageW 仅写入该结构体；
        // 取消息的同时也会调度排队的低级钩子回调
        while unsafe { PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            if msg.message == WM_QUIT {
                quit_during_wait = true;
                break;
            }
        }
        if quit_during_wait {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    if quit_during_wait {
        // 等待期间就被通知退出：WM_QUIT 已被 PeekMessage 取走消费，
        // 不能再走消息泵（GetMessageW 不会再次返回 0），直接进收尾
        log::info!("等待键释放期间收到退出通知，跳过接管");
    } else {
        HOOK_CTX.with(|c| {
            if let Some(mut ctx) = c.take() {
                ctx.armed = true;
                c.set(Some(ctx));
            }
        });
        ARMED.store(true, Ordering::Relaxed);
        log::info!("所有按键均已释放，映射逻辑开始接管");
        run_message_pump(&mut hook, heartbeat_timer, watchdog_timer, raw_hwnd, &shared_pump);
    }

    // SAFETY: 心跳定时器与本线程队列绑定，线程收尾前显式销毁
    unsafe {
        let _ = KillTimer(None, heartbeat_timer);
    }
    // SAFETY: 同上，看门狗定时器
    unsafe {
        let _ = KillTimer(None, watchdog_timer);
    }
    if let Some(hwnd) = raw_hwnd {
        // SAFETY: 窗口由本线程创建且为唯一引用，销毁后不再使用
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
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

/// 钩子线程消息泵：低级钩子的回调经由本线程的 `GetMessageW` 循环被调度。
/// 返回 0（`WM_QUIT`）或 -1（错误）时退出。
///
/// 兼任看门狗：低级钩子可能被系统按 `LowLevelHooksTimeout` 静默摘除，
/// 或被后装的其他程序钩子（如输入法在文本框聚焦时）挤到链尾吞掉事件
/// （表现为计数冻结但用户在打字）。每秒对照 `GetAsyncKeyState` 的真实
/// 按键活动（粘滞位不可靠时兜底采实时按住位）与钩子计数，连续失明即重装钩子自愈
fn run_message_pump(
    hook: &mut KeyboardHook,
    heartbeat_timer: usize,
    watchdog_timer: usize,
    raw_hwnd: Option<HWND>,
    shared: &AppShared,
) {
    let mut msg = MSG::default();
    let mut last_seen = EVENTS_SEEN.load(Ordering::Relaxed);
    let mut blind_ticks: u32 = 0;
    loop {
        // SAFETY: msg 为本线程栈上的合法 MSG，GetMessageW 仅写入该结构体
        let r = unsafe { GetMessageW(&raw mut msg, None, 0, 0) };
        if r.0 == 0 || r.0 == -1 {
            break;
        }
        // 窗口转发：配置窗口线程把失明期流入的键盘消息送进引擎（采集回退主通道）
        if msg.message == WM_APP {
            let mut relayed_any = false;
            if let Some(rx) = CAPTURE_RELAY_RX.get() {
                while shared.capture_on.load(Ordering::Relaxed)
                    && let Ok(ev) = rx.try_recv() {
                    relayed_any = true;
                    log::info!("[窗口转发] 采集事件 code={:#04x} up={}", ev.code, ev.up);
                    HOOK_CTX.with(|cell| {
                        let mut ctx = cell.take().expect("no recurse");
                        let mut out = Vec::new();
                        ctx.engine.handle(ev, &ctx.shared, &mut out);
                        // 采集分支不产出注入事件；防御性丢弃，失明期绝不注入
                        cell.set(Some(ctx));
                    });
                }
                // 会话结束（引擎上报组合后自动关闭 capture_on）：清掉失明期
                // 残留的修饰键按住位——用户随后的 Caps/主键抬起事件不会再被
                // 转发（capture_on 已关），不清理会污染下一场采集（dst 误带
                // Caps）和失明恢复后的正常打字（Caps 卡住、空格变退格）
                if relayed_any && !shared.capture_on.load(Ordering::Relaxed) {
                    HOOK_CTX.with(|cell| {
                        let mut ctx = cell.take().expect("no recurse");
                        ctx.engine.reset_mods();
                        cell.set(Some(ctx));
                    });
                }
            }
            continue;
        }
        // 原始输入回退：LL 钩子静默超阈值且采集开启时，用 WM_INPUT 喂引擎。
        // 只喂采集——失明期原键透传（无法吞），若再走映射注入会双输入
        if msg.message == WM_INPUT && raw_hwnd.is_some_and(|h| msg.hwnd == h) {
            let blind =
                now_ms().saturating_sub(LAST_LL_EVENT_MS.load(Ordering::Relaxed)) > RAW_FALLBACK_AFTER_MS;
            if blind && shared.capture_on.load(Ordering::Relaxed)
                && let Some(ev) = read_raw_keyboard(&msg) {
                log::info!("[原始输入] LL 失明回退：采集事件 code={:#04x} up={}", ev.code, ev.up);
                HOOK_CTX.with(|cell| {
                    let mut ctx = cell.take().expect("no recurse");
                    let mut out = Vec::new();
                    ctx.engine.handle(ev, &ctx.shared, &mut out);
                    // 采集分支不产出注入事件；防御性丢弃，失明期绝不注入
                    cell.set(Some(ctx));
                });
            }
            // SAFETY: 常规窗口消息派发给窗口过程（DefWindowProc 完成原始输入缓冲收尾）
            unsafe {
                DispatchMessageW(&raw const msg);
            }
            continue;
        }
        if msg.message == WM_TIMER {
            if msg.wParam.0 == watchdog_timer {
                let seen_now = EVENTS_SEEN.load(Ordering::Relaxed);
                let activity = crate::had_keyboard_activity() || crate::any_key_down();
                if activity && seen_now == last_seen {
                    blind_ticks += 1;
                    BLINDNESS_DECLARED.store(true, Ordering::Relaxed);
                    if blind_ticks >= WATCHDOG_BLIND_TICKS {
                        log::warn!("[钩子诊断] 检测到按键活动但钩子未收到事件，疑似被摘除/挤吞，重装钩子");
                        match hook.reinstall() {
                            Ok(()) => {
                                HOOK_REINSTALLED.fetch_add(1, Ordering::Relaxed);
                            }
                            Err(e) => log::error!("[钩子诊断] 重装钩子失败: {e}"),
                        }
                        blind_ticks = 0;
                    }
                } else {
                    blind_ticks = 0;
                }
                last_seen = EVENTS_SEEN.load(Ordering::Relaxed);
            } else if msg.wParam.0 == heartbeat_timer {
                log::info!(
                    "[钩子诊断] 心跳：累计事件 {}（注入直通 {}，重装 {}），armed={}",
                    EVENTS_SEEN.load(Ordering::Relaxed),
                    EVENTS_INJECTED.load(Ordering::Relaxed),
                    HOOK_REINSTALLED.load(Ordering::Relaxed),
                    ARMED.load(Ordering::Relaxed)
                );
            }
        }
    }
}

/// 创建消息专用窗口并注册键盘原始输入（`RIDEV_INPUTSINK`：无需焦点即收全量按键）。
/// `WM_INPUT` 点对点投递到本窗口，不经过任何钩子链——LL 钩子被系统或第三方
/// 摘除/挤吞的硬失明场景下，这是唯一还能收到按键的观察通道（采集回退用）
fn create_raw_input_window() -> Option<HWND> {
    // SAFETY: "STATIC" 为系统预注册窗口类；HWND_MESSAGE 父窗口即消息专用窗口，
    // 不可见、不参与焦点，与本线程消息泵配套
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            PCWSTR::null(),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            None,
            None,
        )
    }
    .ok()?;
    let rid = RAWINPUTDEVICE {
        usUsagePage: 0x01, // 通用桌面
        usUsage: 0x06,     // 键盘
        dwFlags: RIDEV_INPUTSINK,
        hwndTarget: hwnd,
    };
    let rid_size = u32::try_from(std::mem::size_of::<RAWINPUTDEVICE>())
        .expect("RAWINPUTDEVICE 大小必在 u32 范围内");
    // SAFETY: rid 为本线程栈上合法结构，目标窗口刚创建成功
    if let Err(e) = unsafe { RegisterRawInputDevices(&[rid], rid_size) } {
        log::error!("[原始输入] 注册键盘原始输入失败，失明回退不可用: {e}");
        // SAFETY: hwnd 刚创建成功且尚未交付其他用途，销毁后不再使用
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
        }
        return None;
    }
    Some(hwnd)
}

/// 从 `WM_INPUT` 消息解出键盘事件（扫描码语义与 LLHOOK 路径一致）。
/// 无扫描码的罕见键（Pause 等 MakeCode=0）返回 `None`
#[expect(
    clippy::as_conversions,
    reason = "Win32 ABI 转换：lParam 承载 HRAWINPUT 句柄，由系统约定保证"
)]
fn read_raw_keyboard(msg: &MSG) -> Option<KeyEvent> {
    let hraw = HRAWINPUT(msg.lParam.0 as *mut core::ffi::c_void);
    let mut hdr_size = u32::try_from(std::mem::size_of::<RAWINPUTHEADER>())
        .expect("RAWINPUTHEADER 大小必在 u32 范围内");
    // SAFETY: WM_INPUT 的 lParam 为系统发放的 HRAWINPUT，本消息处理期间有效；
    // 第一次调用以 None 缓冲区查询所需大小
    let needed = unsafe { GetRawInputData(hraw, RID_INPUT, None, &raw mut hdr_size, hdr_size) };
    if needed == 0 {
        return None;
    }
    // 以 u64 为单元分配保证 8 字节对齐（RAWINPUT 首字段是指针，要求对齐）
    let words = usize::try_from(needed.div_ceil(8))
        .expect("原始输入缓冲区长度必在 usize 范围内");
    let mut buf = vec![0u64; words];
    // SAFETY: buf 字节数按第一次调用返回的大小向上取整分配
    let got = unsafe {
        GetRawInputData(
            hraw,
            RID_INPUT,
            Some(buf.as_mut_ptr().cast::<core::ffi::c_void>()),
            &raw mut hdr_size,
            hdr_size,
        )
    };
    if got == 0 {
        return None;
    }
    // SAFETY: GetRawInputData 成功返回时缓冲区内容为完整的 RAWINPUT 结构，
    // u64 缓冲保证了对齐要求
    let raw = unsafe { &*(buf.as_ptr().cast::<RAWINPUT>()) };
    if raw.header.dwType != RIM_TYPEKEYBOARD.0 {
        return None;
    }
    // SAFETY: dwType 已判定为键盘，联合体取 keyboard 字段是合法访问
    let kb = unsafe { raw.data.keyboard };
    if kb.MakeCode == 0 {
        return None; // 无扫描码的键（如 Pause），两个后端都跳过
    }
    Some(KeyEvent {
        code: kb.MakeCode,
        ext: kb.Flags & RI_KEY_E0 != 0,
        up: kb.Flags & RI_KEY_BREAK != 0,
    })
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
    let (relay_tx, relay_rx) = unbounded::<KeyEvent>();
    let _ = CAPTURE_RELAY_TX.set(relay_tx);
    let _ = CAPTURE_RELAY_RX.set(relay_rx);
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

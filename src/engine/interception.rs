//! Interception 驱动后端：拦截键盘驱动层事件，喂给共享引擎，
//! 引擎输出的合成事件经驱动层 `send` 注入（对系统而言与真实硬件按键无差别，
//! 因此远程桌面/UU远程、管理员权限窗口等场景都能映射——这是双模式存在的原因）。
//!
//! 需要 interception.dll 与 exe 同目录、且系统已安装 Interception 驱动。

use super::Engine;
use crate::AppShared;
use crate::mapping::KeyEvent;
use crossbeam_channel::Receiver;
use kanata_interception as ic;
use kanata_interception::{Device, Interception, KeyState, ScanCode, Stroke};
use std::sync::OnceLock;

/// Interception 的键盘设备号区间（1..=10，官方约定：1-10 键盘、11-20 鼠标）
const KEYBOARD_DEVICES: std::ops::RangeInclusive<Device> = 1..=10;

/// 当前选中拦截的键盘设备号集合。
/// `set_filter` 只接受函数指针（无法捕获），选择集经此 static 传入；
/// `OnceLock` 为空表示未启用按设备选择（拦截全部键盘）
static SELECTED_KEYBOARDS: OnceLock<Vec<Device>> = OnceLock::new();

/// 按设备选择的拦截谓词：仅拦截选中集合内的键盘设备
extern "C" fn selected_keyboards_predicate(dev: Device) -> bool {
    ic::is_keyboard(dev) && SELECTED_KEYBOARDS.get().is_some_and(|list| list.contains(&dev))
}

/// 探测当前在线的 Interception 键盘（设备号 + 硬件 ID）。
/// 硬件 ID 形如 `HID\VID_046D&PID_C31C&...`，跨重启/换 USB 口稳定，
/// 是"生效键盘"配置的持久键。驱动未安装时返回空表
pub fn enumerate_keyboards() -> Vec<(Device, String)> {
    let Some(ctx) = Interception::new() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for dev in KEYBOARD_DEVICES {
        let mut buf = [0u8; 512];
        // 缓冲区按 API 约定传入，返回值为写入长度（u32 → usize 安全放大）
        let len = usize::try_from(ctx.get_hardware_id(dev, &mut buf)).unwrap_or(0);
        let id = String::from_utf8_lossy(&buf[..len.min(buf.len())])
            .trim_end_matches('\0')
            .to_string();
        if !id.is_empty() {
            out.push((dev, id));
        }
    }
    out
}

/// 把配置的硬件 ID 列表解析为设备号集合。
/// 空列表 = 全部键盘（返回 None，用官方谓词）；一个都没匹配上也回落全部
/// （选中的键盘当前不在线时，宁可多拦也不能让映射整体失效）并告警
fn resolve_selection(hardware_ids: &[String]) -> Option<Vec<Device>> {
    if hardware_ids.is_empty() {
        return None;
    }
    let matched: Vec<Device> = enumerate_keyboards()
        .into_iter()
        .filter(|(_, id)| hardware_ids.contains(id))
        .map(|(dev, _)| dev)
        .collect();
    if matched.is_empty() {
        log::warn!(
            "[生效键盘] 配置的 {} 个硬件 ID 当前都不在线，回落为拦截全部键盘",
            hardware_ids.len()
        );
        return None;
    }
    log::info!("[生效键盘] 仅拦截设备号 {matched:?}（{} 个键盘）", matched.len());
    Some(matched)
}

/// `KeyEvent` -> Interception 键盘 Stroke（E0 与按下/抬起翻译进 state 位）
fn to_stroke(ev: KeyEvent, information: u32) -> Stroke {
    let code = ScanCode::try_from(ev.code).unwrap_or(ScanCode::Esc);
    let mut state = if ev.up { KeyState::UP } else { KeyState::DOWN };
    if ev.ext {
        state |= KeyState::E0;
    }
    Stroke::Keyboard {
        code,
        state,
        information,
    }
}

/// 驱动后端主循环（运行在独立线程）。
/// 返回 Err 时由调用方弹窗并退出进程。
pub fn run(exit_rx: &Receiver<()>, shared: &std::sync::Arc<AppShared>) -> anyhow::Result<()> {
    log::info!("等待所有的键释放");
    crate::init_keyboard_state();
    while !crate::are_all_keys_released() {
        // 短间隔轮询，减少 CPU 占用
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    log::info!("所有按键均已释放，程序开始");

    let intercept = Interception::new().ok_or_else(|| {
        anyhow::anyhow!("Interception 驱动初始化失败（本机未安装或未重启生效）")
    })?;
    // 设置拦截过滤器：默认拦截全部键盘；配置了"生效键盘"（硬件 ID 列表）时
    // 仅拦截选中设备，其余键盘直通系统（不参与映射）
    let hardware_ids: Vec<String> = shared
        .keyboards
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let predicate: ic::Predicate = match resolve_selection(&hardware_ids) {
        Some(set) => {
            let _ = SELECTED_KEYBOARDS.set(set);
            selected_keyboards_predicate
        }
        None => ic::is_keyboard,
    };
    intercept.set_filter(predicate, ic::Filter::KeyFilter(ic::KeyFilter::all()));

    let mut strokes = [Stroke::Keyboard {
        code: ScanCode::Esc,
        state: KeyState::empty(),
        information: 0,
    }; 32];

    log::info!("interception 驱动已加载，开始监听键盘事件...");
    let mut engine = Engine::new();
    let mut out: Vec<KeyEvent> = Vec::new();

    loop {
        // 检查退出信号：托盘显式发送，或发送端全部 drop（异常退出路径）
        if matches!(
            exit_rx.try_recv(),
            Ok(()) | Err(crossbeam_channel::TryRecvError::Disconnected)
        ) {
            log::info!("收到退出信号，停止键盘拦截");
            // 退出前抬掉所有仍按下的注入键，避免退出后残留卡键
            out.clear();
            engine.release_all(&mut out);
            send_batch(&intercept, 1, &out, 0);
            return Ok(());
        }
        // 等待键盘事件，超时时间为 1 毫秒（避免阻塞过久）
        let dev = intercept.wait_with_timeout(std::time::Duration::from_millis(1));

        if dev <= 0 {
            continue;
        }
        let num_strokes = usize::try_from(intercept.receive(dev, &mut strokes)).expect("receive 返回非负数量");

        for original_stroke in strokes[..num_strokes].iter().copied() {
            let (code, ext, is_up, information) = if let Stroke::Keyboard { code, state, information } = original_stroke {
                #[expect(clippy::as_conversions, reason = "ScanCode 判别值即扫描码，u16 可容纳")]
                (code as u16, state.contains(KeyState::E0), state.contains(KeyState::UP), information)
            } else {
                // 非键盘事件原样放行
                intercept.send(dev, &[original_stroke]);
                continue;
            };

            out.clear();
            let swallow = engine.handle(KeyEvent { code, ext, up: is_up }, shared, &mut out);
            // 注入跟随触发事件的设备（与单键盘场景下的旧实现完全等价，
            // 多键盘时保持每设备的按键归属）
            send_batch(&intercept, dev, &out, information);
            if !swallow {
                // 引擎判定放行：原样下发物理事件
                intercept.send(dev, &[original_stroke]);
            }
        }
    }
}

/// 把一批合成事件经驱动层注入
fn send_batch(intercept: &Interception, dev: kanata_interception::Device, events: &[KeyEvent], information: u32) {
    if events.is_empty() {
        return;
    }
    let strokes: Vec<Stroke> = events.iter().map(|&ev| to_stroke(ev, information)).collect();
    intercept.send(dev, &strokes);
}

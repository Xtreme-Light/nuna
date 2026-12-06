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
use kanata_interception::{Interception, KeyState, ScanCode, Stroke};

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
    // 设置拦截过滤器：拦截所有键盘事件
    intercept.set_filter(ic::is_keyboard, ic::Filter::KeyFilter(ic::KeyFilter::all()));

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

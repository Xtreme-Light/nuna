//! 双模式共用的映射引擎（纯状态机，不含任何 I/O）。
//!
//! Interception 与 `WH_KEYBOARD_LL` 两个后端适配器都把物理按键事件
//! （扫描码 + E0 + 按下/抬起）喂给 [`Engine::handle`]，由它决定吞/放行，
//! 并把需要注入的合成事件（含抵消/恢复真实修饰键的序列）写入 out 缓冲，
//! 适配器再各自转换为驱动层 Stroke 或 `SendInput` 扫描码注入。
//!
//! 核心不变量（勿破坏，详见各方法注释）：
//! - 注入的 DOWN/UP 严格配对（影子按键修复的根基）
//! - 源修饰键松开立即 flush 相关注入条目（任意松开顺序不卡键）
//! - 真实修饰键组合命中时先抵消抬起、释放时按需恢复按下
//! - 采集会话粘性修饰键（点按 Caps 后再按主键也能采到）

pub mod interception;
pub mod llhook;

use std::sync::atomic::Ordering;

use crate::AppShared;
use crate::mapping::{self, ev_down, ev_up, CaptureMsg, KeyEvent, KeyMapping, M_CAPS};

/// Esc 的扫描码（采集取消键）
const ESC: u16 = 0x01;

/// caps 层内一条已注入的映射：记录原始键码、命中的映射以及需要抵消的真实修饰键，
/// 用于在任意松开顺序下构造与按下序列严格配对的抬起序列
struct InjectedEntry {
    /// 原始物理键（扫描码 + E0），用于把后续 UP/重复 DOWN 路由回来
    code: u16,
    ext: bool,
    /// 命中的映射（抬起序列由它生成）
    mapping: KeyMapping,
    /// 命中时被抵消抬起的真实修饰键位（Caps 不经过系统，无需抵消）
    suppress_bits: u16,
    /// 按下序列（硬件自动重复 DOWN 时重发）
    downs: Vec<KeyEvent>,
}

impl InjectedEntry {
    /// 抬起序列：目标组合反序抬起 + 把仍被物理按住的抵消修饰键恢复按下。
    /// `restore_bits` 由调用方根据"此刻仍按住的修饰键"计算
    fn ups(&self, restore_bits: u16) -> Vec<KeyEvent> {
        let mut v = mapping::mapping_ups(&self.mapping);
        if restore_bits != 0 {
            v.extend(mapping::mods_down_events(restore_bits));
        }
        v
    }
}

/// 映射引擎状态机。每个后端线程持有一个实例，事件串行进入（单线程访问）
pub struct Engine {
    /// 当前物理按住的修饰键位集合
    held_mods: u16,
    /// 采集会话的粘性修饰键集合（按过即计入，UP 不清）
    capture_mods: u16,
    /// 上一个事件时是否处于采集会话（检测会话边界）
    prev_capturing: bool,
    /// `CapsLock` 单击判定：按下后尚未出现任何其它按键事件
    caps_tap_armed: bool,
    /// 已注入且尚未抬起的键（DOWN/UP 配对表）
    injected: Vec<InjectedEntry>,
}

impl Engine {
    pub fn new() -> Self {
        Self {
            held_mods: 0,
            capture_mods: 0,
            prev_capturing: false,
            caps_tap_armed: false,
            injected: Vec::new(),
        }
    }

    /// 处理一个物理按键事件，返回 true 表示吞掉（不下发给系统）。
    /// 需要注入的合成事件按发生顺序追加到 out（适配器负责真正注入）。
    #[expect(clippy::too_many_lines, reason = "按键事件五段分发（修饰键/采集/已注入/查表/放行），段间共享局部状态，拆分反而割裂判定顺序")]
    pub fn handle(&mut self, ev: KeyEvent, shared: &AppShared, out: &mut Vec<KeyEvent>) -> bool {
        let KeyEvent { code, ext, up } = ev;

        // 采集会话边界：false→true（点"采集"按钮）时重置粘性集合。
        // 以当前物理按住的修饰键为起点（点按钮时已经按住的键显然是想计入的），
        // 随后会话内 DOWN 过的修饰键也粘性计入；Esc 取消/上报后整体作废
        let capturing = shared.capture_on.load(Ordering::Relaxed);
        if capturing && !self.prev_capturing {
            self.capture_mods = self.held_mods;
            log::info!(
                "[采集] 会话开始: 继承 held_mods={:#06x} -> capture_mods={:#06x}",
                self.held_mods,
                self.capture_mods
            );
        }
        self.prev_capturing = capturing;

        // ---- 1) 修饰键：维护按住状态；采集模式下吞掉不下发 ----
        if let Some(bit) = mapping::modifier_bit(code, ext) {
            if capturing {
                // 采集期间修饰键不下发（避免误触发 CapsLock 切换/系统快捷键）。
                // held_mods 仍如实维护（采集结束后的引擎状态必须准确），
                // 但粘性集合 capture_mods 只在 DOWN 置位、UP 不清——
                // "点按 Caps 后松开再按 C"是自然习惯，松开不应丢掉该修饰键
                if up {
                    self.held_mods &= !bit;
                } else {
                    self.held_mods |= bit;
                    self.capture_mods |= bit;
                }
                log::info!(
                    "[采集] 修饰键 code={code:#04x} ext={ext} up={up} capture_mods={:#06x}",
                    self.capture_mods
                );
                return true;
            }
            if bit == M_CAPS {
                // CapsLock 从不下发：永不切换系统大小写锁定（v0.1.0/v0.1.1 行为）。
                // 单击语义：按下期间没有任何其它按键事件就松开 = 点击，
                // 按配置注入目标键（默认 Esc，v0.1.2 起可在按键配置中修改）；
                // 用于组合则点击判定作废
                if up {
                    self.held_mods &= !bit;
                    self.flush_entries_with_mod(bit, out);
                    if self.caps_tap_armed {
                        let tap = *shared
                            .tap_action
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        match tap {
                            mapping::TapAction::Esc => {
                                out.push(ev_down(ESC, false));
                                out.push(ev_up(ESC, false));
                            }
                            mapping::TapAction::Backspace => {
                                const BACKSPACE: u16 = 0x0E;
                                out.push(ev_down(BACKSPACE, false));
                                out.push(ev_up(BACKSPACE, false));
                            }
                            mapping::TapAction::None => {}
                        }
                    }
                    self.caps_tap_armed = false;
                } else {
                    self.held_mods |= bit;
                    self.caps_tap_armed = true;
                }
                return true; // 吞掉 CapsLock 本身
            }
            if up {
                self.held_mods &= !bit;
                // 命中组合里包含该修饰键的注入条目必须立即抬起：
                // 用户可能先松修饰键再松主键（例如先松 Caps 再松 C），
                // 若等主键自己的 UP，注入的 Ctrl/方向键就永远停在按下状态
                self.flush_entries_with_mod(bit, out);
            } else {
                self.held_mods |= bit;
            }
            return false; // 其余修饰键本身放行
        }

        // ---- 2) 采集模式：非修饰键即采集结果（Esc 取消），期间全部吞掉 ----
        if capturing {
            if up {
                log::info!("[采集] 非修饰键UP(吞) code={code:#04x} ext={ext}");
            } else {
                log::info!("[采集] 主键 code={code:#04x} ext={ext}（Esc=取消）");
                let msg = if code == ESC {
                    CaptureMsg::Cancelled
                } else {
                    log::info!(
                        "采集到组合: mods={:#06x} code={:#04x} ext={}",
                        self.capture_mods,
                        code,
                        ext
                    );
                    CaptureMsg::Combo {
                        mods: self.capture_mods,
                        code,
                        ext,
                    }
                };
                let _ = shared.capture_tx.send(msg);
                shared.capture_on.store(false, Ordering::Relaxed);
                // 会话结束即自清：capture_mods 的粘性不能跨会话——会话间
                // 若无事件到达引擎（LL 失明期常态），prev_capturing 保持
                // true，下一场采集不会重新继承 held_mods，而是沿用本场
                // 的修饰键集合（"映射为"误带 Caps 的根源）
                self.capture_mods = 0;
                self.prev_capturing = false;
            }
            return true;
        }

        // 到达这里的都是"非采集、非修饰键"的真实按键事件：
        // CapsLock 按下期间只要碰过任何其它键，单击判定即作废
        self.caps_tap_armed = false;

        // ---- 3) 已注入过的键：UP 配对补发 / 重复 DOWN 重发 ----
        if let Some(pos) = self.injected.iter().position(|e| e.code == code && e.ext == ext) {
            if up {
                let entry = self.injected.remove(pos);
                // 仍被物理按住的抵消修饰键要恢复按下（如 Ctrl+X→Home 松开 X 时 Ctrl 还按着）
                let restore_bits = entry.suppress_bits & self.held_mods;
                out.extend(entry.ups(restore_bits));
            } else {
                // 硬件自动重复产生的 DOWN：重发按下序列，保留连续触发的手感
                out.extend(self.injected[pos].downs.iter().copied());
            }
            return true;
        }

        // ---- 4) 查映射表：按下的组合(修饰键集合+主键)精确匹配 ----
        if !up {
            let hit = shared
                .mappings
                // 锁中毒（持锁线程 panic 过）时取出内部数据继续：
                // 映射表是普通数据，恢复旧值好过硬失败
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .find(|m| m.src_mods == self.held_mods && m.src_code == code && m.src_ext == ext)
                .copied();
            if let Some(m) = hit {
                // 原始组合里的真实修饰键（非 Caps）此前已放行、系统认为处于按下态，
                // 注入目标组合前要先抵消抬起，否则会变成 修饰键+目标键 的叠加（如 Ctrl+Home）
                let suppress_bits = m.src_mods & !mapping::M_CAPS;
                if suppress_bits != 0 {
                    out.extend(mapping::mods_up_events(suppress_bits));
                }
                let downs = mapping::mapping_downs(&m);
                out.extend(downs.iter().copied());
                self.injected.push(InjectedEntry {
                    code,
                    ext,
                    mapping: m,
                    suppress_bits,
                    downs,
                });
                return true;
            }
        }

        // ---- 5) 其余事件原样放行 ----
        false
    }

    /// 退出前抬掉所有仍按下的注入键，避免退出后残留卡键。
    /// 全量抬起时不恢复抵消修饰键（退出/兜底路径）
    pub fn release_all(&mut self, out: &mut Vec<KeyEvent>) {
        if !self.injected.is_empty() {
            log::info!("抬起 {} 个仍处于按下状态的注入键", self.injected.len());
        }
        while let Some(entry) = self.injected.pop() {
            out.extend(mapping::mapping_ups(&entry.mapping));
        }
    }

    /// 清空修饰键跟踪状态（`held_mods` + Caps 单击作废标记）。
    /// 用于事件流中断后的状态重建：LL 钩子失明期间修饰键的按下/抬起
    /// 事件可能缺失（如失明中采集会话结束时 Caps 的 UP 没进引擎），
    /// 残留的"按住"位会让后续按键全部被误判为组合（Caps 卡住、空格变退格）
    pub fn reset_mods(&mut self) {
        if self.held_mods != 0 || self.caps_tap_armed {
            log::warn!("[状态重置] 清理失明期残留的修饰键状态: held_mods={:#06x}", self.held_mods);
        }
        self.held_mods = 0;
        self.caps_tap_armed = false;
        self.capture_mods = 0;
        self.prev_capturing = false;
    }

    /// 抬起所有"命中组合包含指定修饰键位"的注入条目（该修饰键被松开时调用）。
    /// `held_mods` 为松开该键后的剩余按住集合，用于决定是否恢复其它抵消修饰键
    fn flush_entries_with_mod(&mut self, bit: u16, out: &mut Vec<KeyEvent>) {
        let mut i = self.injected.len();
        while i > 0 {
            i -= 1;
            if self.injected[i].mapping.src_mods & bit != 0 {
                let entry = self.injected.remove(i);
                let restore_bits = entry.suppress_bits & self.held_mods;
                out.extend(entry.ups(restore_bits));
            }
        }
    }
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mapping::M_LCTRL;
    use crossbeam_channel::unbounded;
    use std::sync::atomic::AtomicBool;
    use std::sync::Mutex;

    fn shared_with(mappings: Vec<KeyMapping>) -> AppShared {
        let (capture_tx, capture_rx) = unbounded();
        AppShared {
            mappings: Mutex::new(mappings),
            tap_action: Mutex::new(mapping::TapAction::default()),
            keyboards: Mutex::new(Vec::new()),
            capture_on: AtomicBool::new(false),
            capture_tx,
            capture_rx,
            ui_open: AtomicBool::new(false),
        }
    }

    fn down(code: u16) -> KeyEvent {
        KeyEvent { code, ext: false, up: false }
    }
    fn up(code: u16) -> KeyEvent {
        KeyEvent { code, ext: false, up: true }
    }

    /// Caps+H → Left 的完整生命周期：按下注入 Left，抬起配对抬起；
    /// 先松 Caps 再松 H 也不卡键（修饰键松开触发 flush）
    #[test]
    fn caps_layer_down_up_pairing_any_release_order() {
        let m = KeyMapping {
            src_mods: M_CAPS,
            src_code: 0x23, // H
            src_ext: false,
            dst_mods: 0,
            dst_code: 0x4B, // Left
            dst_ext: true,
        };
        let shared = shared_with(vec![m]);
        let mut eng = Engine::new();
        let mut out = Vec::new();

        // Caps 按下（吞掉，不切换大小写）→ H 按下（吞，注入 Left down）
        assert!(eng.handle(down(0x3A), &shared, &mut out), "Caps 应被吞掉");
        assert!(eng.handle(down(0x23), &shared, &mut out));
        assert_eq!(out, vec![KeyEvent { code: 0x4B, ext: true, up: false }], "注入 Left 按下");
        out.clear();

        // 先松 Caps（吞掉；映射的 src_mods 含 M_CAPS → 立即 flush 注入条目）。
        // 组合使用过 → 单击判定已作废，不注入 Esc
        assert!(eng.handle(up(0x3A), &shared, &mut out), "松开 Caps 也应被吞掉");
        assert_eq!(out, vec![KeyEvent { code: 0x4B, ext: true, up: true }], "松 Caps 立即抬起注入的 Left");
        out.clear();

        // 后松 H（已无注入条目，放行）
        assert!(!eng.handle(up(0x23), &shared, &mut out));
        assert_eq!(out.len(), 0, "松开 H 后不应再有待注入事件");
    }

    /// `CapsLock` 单击 = Esc：按下期间没有任何其它按键事件时，松开注入 Esc；
    /// 期间碰过其它键（即使未命中映射）则不注入
    #[test]
    fn caps_single_tap_yields_esc() {
        let shared = shared_with(vec![]);
        let mut eng = Engine::new();
        let mut out = Vec::new();

        // 纯单击：Caps 按下 → 松开，注入 Esc 按下+抬起
        assert!(eng.handle(down(0x3A), &shared, &mut out));
        assert!(out.is_empty(), "按下时不注入");
        assert!(eng.handle(up(0x3A), &shared, &mut out));
        assert_eq!(
            out,
            vec![
                KeyEvent { code: 0x01, ext: false, up: false }, // Esc down
                KeyEvent { code: 0x01, ext: false, up: true },  // Esc up
            ],
            "单击 Caps 注入一次 Esc"
        );

        // 按下 Caps 后碰了未映射键 G 再松开：不注入 Esc
        out.clear();
        assert!(eng.handle(down(0x3A), &shared, &mut out));
        assert!(!eng.handle(down(0x22), &shared, &mut out), "G 未映射应放行");
        assert!(eng.handle(up(0x3A), &shared, &mut out));
        assert!(out.is_empty(), "组合判定期间的单击不应产生 Esc");
    }

    /// 采集会话期间按 Caps：一律吞掉（含松开），不触发单击 Esc、不污染采集上报
    #[test]
    fn caps_tap_suppressed_during_capture() {
        let shared = shared_with(vec![]);
        let mut eng = Engine::new();
        let mut out = Vec::new();

        shared.capture_on.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(eng.handle(down(0x3A), &shared, &mut out));
        assert!(eng.handle(up(0x3A), &shared, &mut out));
        assert!(out.is_empty(), "采集期间不应有任何注入（含单击 Esc）");
        assert!(
            shared.capture_rx.try_recv().is_err(),
            "修饰键松开不应结束采集或上报"
        );
        assert!(shared.capture_on.load(std::sync::atomic::Ordering::Relaxed), "采集会话应继续");
    }

    /// 任意松开顺序不卡键：先松主键 H（配对抬起 Left），再松 Caps（无 Esc）
    #[test]
    fn key_release_before_caps_still_pairs() {
        let m = KeyMapping {
            src_mods: M_CAPS,
            src_code: 0x23, // H
            src_ext: false,
            dst_mods: 0,
            dst_code: 0x4B, // Left
            dst_ext: true,
        };
        let shared = shared_with(vec![m]);
        let mut eng = Engine::new();
        let mut out = Vec::new();

        eng.handle(down(0x3A), &shared, &mut out);
        eng.handle(down(0x23), &shared, &mut out);
        out.clear();

        // 先松 H：配对抬起注入的 Left
        assert!(eng.handle(up(0x23), &shared, &mut out));
        assert_eq!(out, vec![KeyEvent { code: 0x4B, ext: true, up: true }]);
        out.clear();

        // 再松 Caps：条目已清空，且单击判定早被 H 事件作废 → 无任何注入
        assert!(eng.handle(up(0x3A), &shared, &mut out));
        assert_eq!(out.len(), 0, "不应残留注入，也不应触发单击 Esc");
    }

    /// 硬件自动重复：按住 Caps+H 期间 H 的重复 DOWN 重发按下序列（保持连续手感），
    /// 后续松开仍严格配对，不叠加注入条目
    #[test]
    fn injected_key_repeat_redowns_while_held() {
        let m = KeyMapping {
            src_mods: M_CAPS,
            src_code: 0x23, // H
            src_ext: false,
            dst_mods: 0,
            dst_code: 0x4B, // Left
            dst_ext: true,
        };
        let shared = shared_with(vec![m]);
        let mut eng = Engine::new();
        let mut out = Vec::new();

        eng.handle(down(0x3A), &shared, &mut out);
        eng.handle(down(0x23), &shared, &mut out);
        out.clear();

        // 硬件重复产生的两次 DOWN：各重发一次 Left 按下
        eng.handle(down(0x23), &shared, &mut out);
        eng.handle(down(0x23), &shared, &mut out);
        assert_eq!(out.len(), 2, "每次重复 DOWN 重发一次注入按下");
        assert!(out.iter().all(|e| !e.up), "重复重发只含按下事件");
        out.clear();

        // 松开：只抬起一次（没有因重复产生的多余条目）
        eng.handle(up(0x3A), &shared, &mut out);
        assert_eq!(out, vec![KeyEvent { code: 0x4B, ext: true, up: true }]);
        eng.handle(up(0x23), &shared, &mut out);
        assert_eq!(out.len(), 1, "重复 DOWN 不新增配对条目");
    }

    /// Esc 本身作为普通键（非采集期间）未被映射时应原样放行——
    /// 单击 Caps 注入的 Esc 依赖这一路径回收（up 与 down 对称放行）
    #[test]
    fn plain_esc_passes_through_when_unmapped() {
        let shared = shared_with(vec![]);
        let mut eng = Engine::new();
        let mut out = Vec::new();

        assert!(!eng.handle(down(0x01), &shared, &mut out), "Esc down 放行");
        assert!(!eng.handle(up(0x01), &shared, &mut out), "Esc up 放行");
        assert_eq!(out.len(), 0, "Esc 独立放行不应产生注入");
    }

    /// Caps 单击行为可配置：Esc（默认兼容）/ 退格 / 关闭——三类都必须
    /// 与硬编码版语义一致（按下+抬起成对、仅在"未碰其它键"时触发）
    #[test]
    fn caps_single_tap_configurable_action() {
        let shared = shared_with(vec![]);
        let mut eng = Engine::new();
        let mut out = Vec::new();

        // 退格
        *shared
            .tap_action
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = mapping::TapAction::Backspace;
        assert!(eng.handle(down(0x3A), &shared, &mut out), "Caps 按下吞掉");
        assert!(eng.handle(up(0x3A), &shared, &mut out), "Caps 松开吞掉");
        assert_eq!(
            out,
            vec![
                KeyEvent { code: 0x0E, ext: false, up: false },
                KeyEvent { code: 0x0E, ext: false, up: true },
            ]
        );
        out.clear();

        // 关闭：Caps 仍被吞掉但不注入任何键
        *shared
            .tap_action
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = mapping::TapAction::None;
        assert!(eng.handle(down(0x3A), &shared, &mut out));
        assert!(eng.handle(up(0x3A), &shared, &mut out));
        assert_eq!(out.len(), 0, "关闭单击行为后不得有任何注入");
    }

    /// 失明残留治理：Caps 的 `UP` 因事件流中断丢失后，`reset_mods` 必须让
    /// 后续普通打字恢复原样（不再被误判为 Caps 组合——空格变退格的修复）
    #[test]
    fn reset_mods_clears_stale_caps_from_interrupted_stream() {
        // Caps+Space → Backspace 的映射在场
        let m = KeyMapping {
            src_mods: M_CAPS,
            src_code: 0x39, // Space
            src_ext: false,
            dst_mods: 0,
            dst_code: 0x0E, // Backspace
            dst_ext: false,
        };
        let shared = shared_with(vec![m]);
        let mut eng = Engine::new();
        let mut out = Vec::new();

        // Caps 按下后事件流中断（失明），UP 永远没有到达引擎
        assert!(eng.handle(down(0x3A), &shared, &mut out), "Caps 按下吞掉");
        assert_eq!(out.len(), 0);

        // 状态重置（失明恢复 / 转发采集会话结束时调用）
        eng.reset_mods();

        // 此后普通空格必须原样放行，绝不能因残留 Caps 位变成退格注入
        assert!(!eng.handle(down(0x39), &shared, &mut out), "重置后空格按下调放行");
        assert!(!eng.handle(up(0x39), &shared, &mut out), "重置后空格抬起放行");
        assert_eq!(out.len(), 0, "重置后普通按键不得产生任何注入");
    }

    /// 采集会话结束必须自清粘性修饰键：会话间无事件到达引擎时（LL 失明期
    /// 常态），下一场采集不得沿用上一场的 `capture_mods`（"映射为"误带 Caps）
    #[test]
    fn capture_session_end_clears_sticky_mods() {
        use std::sync::atomic::Ordering as AtomicOrdering;

        let shared = shared_with(vec![]);
        let mut eng = Engine::new();
        let mut out = Vec::new();

        // 会话 1：Caps+H —— 上报后自动结束会话
        shared.capture_on.store(true, AtomicOrdering::Relaxed);
        assert!(eng.handle(down(0x3A), &shared, &mut out), "Caps 修饰键吞掉");
        assert!(eng.handle(down(0x23), &shared, &mut out), "H 主键吞掉");
        assert!(!shared.capture_on.load(AtomicOrdering::Relaxed), "上报后自动退出采集");

        // 会话间无任何事件流入引擎（失明期），钩子线程在转发会话结束时
        // 调 reset_mods 清掉脏 held_mods（真实链路见 llhook 的 WM_APP 分支）
        eng.reset_mods();

        // 直接开第二场采集按 ←
        shared.capture_on.store(true, AtomicOrdering::Relaxed);
        assert!(eng.handle(
            KeyEvent { code: 0x4B, ext: true, up: false },
            &shared,
            &mut out
        ));
        assert!(!shared.capture_on.load(AtomicOrdering::Relaxed), "第二场同样上报后退出");

        // 第一条：Caps+H；第二条必须是裸 ←（mods=0，不得残留会话 1 的 Caps 位）
        match shared.capture_rx.try_recv() {
            Ok(CaptureMsg::Combo { mods, code, .. }) => {
                assert_eq!((mods, code), (M_CAPS, 0x23), "会话 1 组合应为 Caps+H");
            }
            other => panic!("会话 1 应上报组合，实际 {other:?}"),
        }
        match shared.capture_rx.try_recv() {
            Ok(CaptureMsg::Combo { mods, code, ext }) => {
                assert_eq!((mods, code, ext), (0, 0x4B, true), "会话 2 应为裸 ←，不得带 Caps");
            }
            other => panic!("会话 2 应上报组合，实际 {other:?}"),
        }
    }

    /// 真实修饰键组合命中（Ctrl+X→Home）：注入前抵消抬起 Ctrl，松开时按需恢复
    #[test]
    fn real_modifier_suppress_and_restore() {
        let m = KeyMapping {
            src_mods: M_LCTRL,
            src_code: 0x2D, // X
            src_ext: false,
            dst_mods: 0,
            dst_code: 0x47, // Home（Numpad7）
            dst_ext: true,
        };
        let shared = shared_with(vec![m]);
        let mut eng = Engine::new();
        let mut out = Vec::new();

        assert!(!eng.handle(down(0x1D), &shared, &mut out), "Ctrl 放行");
        assert!(eng.handle(down(0x2D), &shared, &mut out), "Ctrl+X 命中吞掉");
        assert_eq!(
            out,
            vec![
                KeyEvent { code: 0x1D, ext: false, up: true },   // 抵消抬起 Ctrl
                KeyEvent { code: 0x47, ext: true, up: false },   // 注入 Home 按下
            ]
        );
        out.clear();

        // 松 X：Ctrl 仍被物理按住 → 抬 Home + 恢复 Ctrl 按下
        assert!(eng.handle(up(0x2D), &shared, &mut out));
        assert_eq!(
            out,
            vec![
                KeyEvent { code: 0x47, ext: true, up: true },    // 抬 Home
                KeyEvent { code: 0x1D, ext: false, up: false },  // 恢复 Ctrl
            ]
        );
    }

    /// 采集会话粘性：点按 Caps（按下即松）后再按 C，组合仍计入 Caps
    #[test]
    fn capture_sticky_modifiers() {
        let shared = shared_with(vec![]);
        let mut eng = Engine::new();
        let mut out = Vec::new();

        shared.capture_on.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(eng.handle(down(0x3A), &shared, &mut out), "采集期间 Caps 吞掉");
        assert!(eng.handle(up(0x3A), &shared, &mut out), "松开也吞掉（粘性保留）");
        assert!(eng.handle(down(0x2E), &shared, &mut out), "主键吞掉并上报");
        let msg = shared.capture_rx.try_recv().expect("应收到组合上报");
        match msg {
            CaptureMsg::Combo { mods, code, .. } => {
                assert_eq!(mods, M_CAPS, "松开的 Caps 仍计入组合");
                assert_eq!(code, 0x2E);
            }
            CaptureMsg::Cancelled => panic!("不应是取消"),
        }
        assert!(!shared.capture_on.load(std::sync::atomic::Ordering::Relaxed), "上报后自动退出采集");
    }
}

//! 按键映射配置窗口（类似 `SharpKeys` 的配置方式）：
//! 左侧"原始键位"、右侧"映射为"，各自通过点击"采集"后直接按组合键录入；
//! 列表展示全部映射，支持删除、恢复默认；"保存并应用"写入 config.json
//! 并立即替换拦截线程正在使用的映射表（无需重启）。
//!
//! 窗口运行在独立线程上（原生 Win32 控件，各自消息循环，与托盘的 tao 循环互不干扰）。
//! 采集期间拦截线程会把所有按键吞掉只做记录，因此按键不会真的生效
//! （例如采集 Caps 时不会切换大小写锁定）。

use crate::engine::llhook;
use crate::mapping::{self, CaptureMsg, KeyEvent, KeyMapping};
use crate::AppShared;
use native_windows_gui as nwg;
use std::cell::RefCell;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MAPVK_VK_TO_VSC, MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, VK_CAPITAL, VK_NUMLOCK, VK_SCROLL, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, MessageBoxW, SetWindowsHookExW, IDYES, MB_ICONQUESTION, MB_YESNO,
    UnhookWindowsHookEx, WH_KEYBOARD,
};

// 采集钩子回调读共享态用的本线程 Arc<AppShared> 镜像
// （Win32 回调是自由函数，拿不到 run_ui 的闭包捕获）
thread_local! {
    static UI_SHARED: RefCell<Option<Arc<AppShared>>> = const { RefCell::new(None) };
}

/// 配置窗口线程域 `WH_KEYBOARD` 钩子：把流入本线程窗口（焦点所在）的键盘
/// 消息转发给引擎做采集（SharpKeys 同思路——采集走焦点窗口自身消息，
/// 不依赖全局钩子）。LL 钩子健康时会吞掉采集期按键（消息不再流入窗口，
/// 本钩子自然静默）；LL 失明时消息照常流入，本钩子成为采集的唯一来源。
/// 两条路径天然互斥，不会重复上报
#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Win32 回调 ABI 的宽度转换：wParam 承载 VK 码（0..=255）、lParam 位域布局由消息约定保证（高位标志位按位提取不关心符号）"
)]
unsafe extern "system" fn ui_capture_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let capturing = UI_SHARED.with(|s| {
            s.borrow()
                .as_ref()
                .is_some_and(|sh| sh.capture_on.load(Ordering::SeqCst))
        });
        if capturing {
            let vk = wparam.0 as u16;
            let lp = lparam.0 as u32;
            // lParam 布局同 WM_KEYDOWN：16-23 位扫描码、24 位扩展、31 位抬起
            let mut scan = ((lp >> 16) & 0xFF) as u16;
            if scan == 0 {
                // SAFETY: 无副作用参数，仅查询静态映射表
                scan = unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC) } as u16;
            }
            if scan != 0 {
                llhook::relay_capture_event(KeyEvent {
                    code: scan,
                    ext: (lp >> 24) & 1 != 0,
                    up: (lp >> 31) & 1 != 0,
                });
            }
        }
    }
    // SAFETY: 参数原样按值转发给钩子链下一环，纯转发不吞事件
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// 配置窗口打开模式
#[derive(Clone, Copy)]
pub enum OpenMode {
    /// 托盘菜单正常打开
    Normal,
    /// `--test-capture` 自测：打开后自动进入"原始键位"采集
    /// （自动化冒烟测试用，无人工点击）
    AutoCaptureSrc,
}

/// 打开配置窗口；若已打开则忽略（单实例）
pub fn open(shared: Arc<AppShared>, mode: OpenMode) {
    if shared.ui_open.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        log::info!("打开按键配置窗口");
        if let Err(e) = run_ui(std::sync::Arc::clone(&shared), mode) {
            log::error!("配置窗口出错: {e:#}");
            crate::fatal_dialog("nuna 配置窗口出错", &format!("{e:#}"));
        }
        // 兜底：关窗后采集模式必须关闭，否则键盘会被一直吞掉
        shared.capture_on.store(false, Ordering::SeqCst);
        shared.ui_open.store(false, Ordering::SeqCst);
        log::info!("按键配置窗口已关闭");
    });
}

/// 正在采集哪个槽位
#[derive(Clone, Copy, PartialEq)]
enum Slot {
    Src,
    Dst,
}

/// 采集到的一个组合
#[derive(Clone, Copy)]
struct Combo {
    mods: u16,
    code: u16,
    ext: bool,
}

impl Combo {
    fn display(self) -> String {
        mapping::combo_display(self.mods, self.code, self.ext)
    }
}

struct UiState {
    rows: Vec<KeyMapping>,
    src: Option<Combo>,
    dst: Option<Combo>,
    capturing: Option<Slot>,
}

/// 采集区动态预览：实时显示"原始键位 → 映射键位"的关系，
/// 两侧未采齐时用 … 占位；都采齐后提示可添加。
/// 提示行默认显示操作说明，任一槽位有值即切换为预览。
fn update_hint(hint: &nwg::Label, src: Option<Combo>, dst: Option<Combo>) {
    let text = match (src, dst) {
        (None, None) => {
            "点\"采集\"后直接按组合键（修饰键按过即计入，如按 CapsLock 后再按 C；Esc 取消）。添加后立即生效。"
                .to_string()
        }
        (Some(s), Some(d)) => {
            format!("待添加：{} → {}（点\"添加映射\"后生效）", s.display(), d.display())
        }
        (Some(s), None) => format!("已采集 {} → …（请采集\"映射为\"）", s.display()),
        (None, Some(d)) => format!("已采集 … → {}（请采集\"原始键位\"）", d.display()),
    };
    hint.set_text(&text);
}

#[expect(clippy::too_many_lines, reason = "nwg 窗口构建：控件声明与事件绑定按创建顺序成对出现，拆分会割裂构建流程")]
fn run_ui(shared: Arc<AppShared>, mode: OpenMode) -> Result<(), nwg::NwgError> {
    // 进入配置窗口前记录锁定键状态，退出时还原（失明期采集可能透传切换它们）
    let lock_state = record_lock_toggles();

    nwg::init()?;

    // nwg 控件创建时若全局字体为 None，会 WM_SETFONT(NULL) → 控件回落到遗留
    // SYSTEM 光栅字体，渲染发虚（用户反馈的"字体模糊"根源）。
    // 全局设 Segoe UI（中文经 font-linking 回落 Microsoft YaHei UI），
    // nwg 建字体用 CLEARTYPE_QUALITY。布局按 96dpi 固定像素设计，
    // 未启用 nwg 的 high-dpi feature，字号即物理像素：12px ≈ 标准对话框 9pt。
    let mut ui_font = nwg::Font::default();
    nwg::Font::builder()
        .family("Segoe UI")
        .size(12)
        .build(&mut ui_font)?;
    nwg::Font::set_global_default(Some(ui_font));
    // 标题/分节标题字体：同族加粗，保持平台一致性
    let mut bold_font = nwg::Font::default();
    nwg::Font::builder()
        .family("Segoe UI")
        .size(12)
        .weight(700)
        .build(&mut bold_font)?;
    let mut title_font = nwg::Font::default();
    nwg::Font::builder()
        .family("Segoe UI")
        .size(14)
        .weight(700)
        .build(&mut title_font)?;

    let mut window = nwg::Window::default();
    nwg::Window::builder()
        .size((672, 624))
        .position((240, 150))
        .title("nuna 按键映射配置")
        .flags(nwg::WindowFlags::WINDOW | nwg::WindowFlags::VISIBLE)
        .build(&mut window)?;
    set_window_icons(&window);

    // ── 状态头：标题 + 当前后端模式徽标（驱动/钩子），一眼可知全场景与否 ──
    let mut title_lbl = nwg::Label::default();
    nwg::Label::builder()
        .text("按键映射")
        .font(Some(&title_font))
        .size((200, 26))
        .position((12, 12))
        .parent(&window)
        .flags(nwg::LabelFlags::VISIBLE)
        .build(&mut title_lbl)?;

    let mut mode_lbl = nwg::Label::default();
    nwg::Label::builder()
        .text(if crate::driver_mode_active() {
            "● 驱动模式（全场景生效）"
        } else {
            "○ 钩子模式（免驱动，远程/管理员窗口受限）"
        })
        .size((330, 22))
        .position((324, 16))
        .parent(&window)
        .flags(nwg::LabelFlags::VISIBLE)
        .build(&mut mode_lbl)?;

    // ── 分节：采集 ──
    let mut sec_capture = nwg::Label::default();
    nwg::Label::builder()
        .text("采集")
        .font(Some(&bold_font))
        .size((60, 22))
        .position((12, 50))
        .parent(&window)
        .flags(nwg::LabelFlags::VISIBLE)
        .build(&mut sec_capture)?;

    let mut lbl_src = nwg::Label::default();
    nwg::Label::builder()
        .text("原始键位:")
        .size((72, 22))
        .position((12, 80))
        .parent(&window)
        .flags(nwg::LabelFlags::VISIBLE)
        .build(&mut lbl_src)?;

    let mut src_txt = nwg::TextInput::default();
    nwg::TextInput::builder()
        .text("（未采集）")
        .size((416, 26))
        .position((88, 76))
        .parent(&window)
        .flags(nwg::TextInputFlags::VISIBLE)
        .readonly(true)
        .build(&mut src_txt)?;

    let mut cap_src_btn = nwg::Button::default();
    nwg::Button::builder()
        .text("采集")
        .size((92, 28))
        .position((516, 75))
        .parent(&window)
        .flags(nwg::ButtonFlags::VISIBLE)
        .build(&mut cap_src_btn)?;

    let mut lbl_dst = nwg::Label::default();
    nwg::Label::builder()
        .text("映射为:")
        .size((72, 22))
        .position((12, 114))
        .parent(&window)
        .flags(nwg::LabelFlags::VISIBLE)
        .build(&mut lbl_dst)?;

    let mut dst_txt = nwg::TextInput::default();
    nwg::TextInput::builder()
        .text("（未采集）")
        .size((416, 26))
        .position((88, 110))
        .parent(&window)
        .flags(nwg::TextInputFlags::VISIBLE)
        .readonly(true)
        .build(&mut dst_txt)?;

    let mut cap_dst_btn = nwg::Button::default();
    nwg::Button::builder()
        .text("采集")
        .size((92, 28))
        .position((516, 109))
        .parent(&window)
        .flags(nwg::ButtonFlags::VISIBLE)
        .build(&mut cap_dst_btn)?;

    let mut hint = nwg::Label::default();
    nwg::Label::builder()
        .text("点\"采集\"后直接按组合键（修饰键按过即计入，如按 CapsLock 后再按 C；Esc 取消）。添加后立即生效。")
        .size((648, 20))
        .position((12, 148))
        .parent(&window)
        .flags(nwg::LabelFlags::VISIBLE)
        .build(&mut hint)?;

    // ── 分节：行为 ──
    let mut sec_behavior = nwg::Label::default();
    nwg::Label::builder()
        .text("行为")
        .font(Some(&bold_font))
        .size((60, 22))
        .position((12, 178))
        .parent(&window)
        .flags(nwg::LabelFlags::VISIBLE)
        .build(&mut sec_behavior)?;

    // Caps 单击行为（内置映射的可配置项）：下拉框改完立即生效并保存
    let mut tap_lbl = nwg::Label::default();
    nwg::Label::builder()
        .text("Caps 单击:")
        .size((72, 22))
        .position((12, 208))
        .parent(&window)
        .flags(nwg::LabelFlags::VISIBLE)
        .build(&mut tap_lbl)?;

    let mut tap_combo = nwg::ComboBox::<mapping::TapAction>::default();
    let current_tap_idx = {
        let current = *shared
            .tap_action
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match current {
            mapping::TapAction::Esc => 0,
            mapping::TapAction::Backspace => 1,
            mapping::TapAction::None => 2,
        }
    };
    nwg::ComboBox::builder()
        .size((190, 26))
        .position((88, 204))
        .parent(&window)
        .flags(nwg::ComboBoxFlags::VISIBLE)
        .collection(vec![
            mapping::TapAction::Esc,
            mapping::TapAction::Backspace,
            mapping::TapAction::None,
        ])
        .selected_index(Some(current_tap_idx))
        .build(&mut tap_combo)?;

    // 生效键盘（仅驱动模式有效）：默认全部；可指定只对某个键盘做映射。
    // 变更即时保存，重启 nuna 生效（驱动后端启动时构建拦截选择集）
    let mut kb_lbl = nwg::Label::default();
    nwg::Label::builder()
        .text("生效键盘:")
        .size((66, 22))
        .position((312, 208))
        .parent(&window)
        .flags(nwg::LabelFlags::VISIBLE)
        .build(&mut kb_lbl)?;

    // (设备号, 硬件 ID)；驱动未装时为空 → 下拉框禁用并提示
    let kb_devices = crate::engine::interception::enumerate_keyboards();
    let configured: Vec<String> = shared
        .keyboards
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let mut kb_items: Vec<String> = vec!["全部键盘（默认）".to_string()];
    kb_items.extend(kb_devices.iter().map(|(dev, hw)| format!("键盘{dev} · {}", short_kb_name(hw))));
    // 已配置但当前不在线的设备也列出（提示状态，避免显示与事实不符）
    let mut selected_kb_idx = 0;
    for hw in &configured {
        if let Some(i) = kb_devices.iter().position(|(_, h)| h == hw) {
            selected_kb_idx = i + 1;
        } else {
            kb_items.push(format!("{}（当前不在线）", short_kb_name(hw)));
            selected_kb_idx = kb_items.len() - 1;
        }
    }
    let kb_combo_enabled = !kb_devices.is_empty();
    if !kb_combo_enabled {
        kb_items = vec!["全部（驱动模式下可指定）".to_string()];
        selected_kb_idx = 0;
    }
    let mut kb_combo = nwg::ComboBox::<String>::default();
    nwg::ComboBox::builder()
        .size((270, 26))
        .position((382, 204))
        .parent(&window)
        .flags(nwg::ComboBoxFlags::VISIBLE)
        .collection(kb_items)
        .selected_index(Some(selected_kb_idx))
        .build(&mut kb_combo)?;
    kb_combo.set_enabled(kb_combo_enabled);

    // ── 分节：映射列表 ──
    let mut sec_list = nwg::Label::default();
    nwg::Label::builder()
        .text("映射列表")
        .font(Some(&bold_font))
        .size((90, 22))
        .position((12, 240))
        .parent(&window)
        .flags(nwg::LabelFlags::VISIBLE)
        .build(&mut sec_list)?;
    let mut sec_list_hint = nwg::Label::default();
    nwg::Label::builder()
        .text("首行为内置行为，不可删除")
        .size((200, 22))
        .position((456, 240))
        .parent(&window)
        .flags(nwg::LabelFlags::VISIBLE)
        .build(&mut sec_list_hint)?;

    let mut list = nwg::ListView::default();
    nwg::ListView::builder()
        .size((648, 276))
        .position((12, 268))
        .parent(&window)
        .flags(nwg::ListViewFlags::VISIBLE | nwg::ListViewFlags::SINGLE_SELECTION)
        // 默认是 Simple（无列模式）：insert_column 静默无效、第二列文本不显示，
        // 必须显式 Detailed（报表样式）才有"原始键位 | 映射为"的左右对照
        .list_style(nwg::ListViewStyle::Detailed)
        .ex_flags(nwg::ListViewExFlags::GRID | nwg::ListViewExFlags::FULL_ROW_SELECT)
        .build(&mut list)?;
    list.set_headers_enabled(true);
    list.insert_column(nwg::InsertListViewColumn {
        index: None,
        fmt: None,
        width: Some(312),
        text: Some("原始键位".to_string()),
    });
    list.insert_column(nwg::InsertListViewColumn {
        index: None,
        fmt: None,
        width: Some(312),
        text: Some("映射为".to_string()),
    });

    let mut add_btn = nwg::Button::default();
    nwg::Button::builder()
        .text("添加映射")
        .size((110, 30))
        .position((12, 556))
        .parent(&window)
        .flags(nwg::ButtonFlags::VISIBLE)
        .build(&mut add_btn)?;

    let mut del_btn = nwg::Button::default();
    nwg::Button::builder()
        .text("删除选中")
        .size((110, 30))
        .position((134, 556))
        .parent(&window)
        .flags(nwg::ButtonFlags::VISIBLE)
        .build(&mut del_btn)?;

    let mut reset_btn = nwg::Button::default();
    nwg::Button::builder()
        .text("恢复默认")
        .size((110, 30))
        .position((256, 556))
        .parent(&window)
        .flags(nwg::ButtonFlags::VISIBLE)
        .build(&mut reset_btn)?;

    // 显性关闭出口（自动生效后"保存并应用"已无实义，撤下换成关闭）
    let mut close_btn = nwg::Button::default();
    nwg::Button::builder()
        .text("关闭")
        .size((100, 30))
        .position((560, 556))
        .parent(&window)
        .flags(nwg::ButtonFlags::VISIBLE)
        .build(&mut close_btn)?;

    let mut status = nwg::Label::default();
    nwg::Label::builder()
        .text("")
        .size((648, 24))
        .position((12, 592))
        .parent(&window)
        .flags(nwg::LabelFlags::VISIBLE)
        .build(&mut status)?;

    let mut timer = nwg::AnimationTimer::default();
    nwg::AnimationTimer::builder()
        .parent(&window)
        .interval(std::time::Duration::from_millis(100))
        .active(true) // nwg 默认 active:false，不启动则 OnTimerTick 永不触发，capture_rx 无人轮询
        .build(&mut timer)?;

    // 采集回退钩子（SharpKeys 思路）：本线程（持有焦点的配置窗口）装线程域
    // WH_KEYBOARD 钩子，LL 失明期把窗口键盘消息转发给引擎，采集不中断
    UI_SHARED.with(|s| *s.borrow_mut() = Some(Arc::clone(&shared)));
    // SAFETY: 无参数，仅返回当前线程 id
    let ui_tid = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
    // SAFETY: dwThreadId 传当前线程 id（0 会变成全局钩子）；本线程即将进入
    // dispatch_thread_events 消息循环，线程域钩子在其中被调度
    let ui_hook = unsafe { SetWindowsHookExW(WH_KEYBOARD, Some(ui_capture_hook), None, ui_tid) };
    if let Err(e) = &ui_hook {
        log::error!("[采集回退] 安装线程域键盘钩子失败: {e}");
    }

    // 初始状态 = 拦截线程当前正在使用的映射
    let init_rows = shared.mappings.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    refresh_list(&list, &init_rows, current_tap(&shared));

    let state = RefCell::new(UiState {
        rows: init_rows,
        src: None,
        dst: None,
        capturing: None,
    });

    if matches!(mode, OpenMode::AutoCaptureSrc) {
        // --test-capture 自测模式：等价于人工点了一次"采集"按钮
        // （线程域钩子已装好，注入的按键经窗口消息流入即可被转发采集）
        state.borrow_mut().capturing = Some(Slot::Src);
        shared.capture_on.store(true, Ordering::SeqCst);
        src_txt.set_text("请按下组合键…（Esc 取消）");
        log::info!("[自测] 已自动进入原始键位采集，等待注入按键");
    }

    let window_handle = window.handle;
    let handler = nwg::full_bind_event_handler(&window_handle, move |evt, _data, handle| {
        use nwg::Event;
        match evt {
            Event::OnButtonClick => {
                if handle == cap_src_btn {
                    state.borrow_mut().capturing = Some(Slot::Src);
                    shared.capture_on.store(true, Ordering::SeqCst);
                    src_txt.set_text("请按下组合键…（Esc 取消）");
                    status.set_text("");
                    // 采集状态可视化：按钮变文案、禁用另一槽位避免误触
                    cap_src_btn.set_text("采集中…按组合键");
                    cap_dst_btn.set_enabled(false);
                } else if handle == cap_dst_btn {
                    state.borrow_mut().capturing = Some(Slot::Dst);
                    shared.capture_on.store(true, Ordering::SeqCst);
                    dst_txt.set_text("请按下组合键…（Esc 取消）");
                    status.set_text("");
                    cap_dst_btn.set_text("采集中…按组合键");
                    cap_src_btn.set_enabled(false);
                } else if handle == add_btn {
                    let mut st = state.borrow_mut();
                    if let (Some(src), Some(dst)) = (st.src, st.dst) {
                        let new_row = KeyMapping {
                            src_mods: src.mods,
                            src_code: src.code,
                            src_ext: src.ext,
                            dst_mods: dst.mods,
                            dst_code: dst.code,
                            dst_ext: dst.ext,
                        };
                        // 同源查重：同一原始键位只允许一条映射（与引擎的精确匹配
                        // 语义一致），重复录入时询问覆盖还是放弃
                        match st.rows.iter().position(|m| {
                            m.src_mods == src.mods
                                && m.src_code == src.code
                                && m.src_ext == src.ext
                        }) {
                            Some(pos) if !ask_overwrite(&src.display(), &st.rows[pos].dst_display()) => {
                                status.set_text("已放弃本次添加");
                            }
                            Some(pos) => {
                                st.rows.remove(pos);
                                st.rows.push(new_row);
                                refresh_list(&list, &st.rows, current_tap(&shared));
                                status.set_text(&apply_status(&shared, &st.rows, "已覆盖原有映射"));
                            }
                            None => {
                                st.rows.push(new_row);
                                refresh_list(&list, &st.rows, current_tap(&shared));
                                status.set_text(&apply_status(&shared, &st.rows, "已添加"));
                            }
                        }
                        st.src = None;
                        st.dst = None;
                        src_txt.set_text("（未采集）");
                        dst_txt.set_text("（未采集）");
                        update_hint(&hint, st.src, st.dst);
                    } else {
                        status.set_text("请先采集原始键位和映射目标");
                    }
                } else if handle == del_btn {
                    let mut st = state.borrow_mut();
                    if let Some(idx) = list.selected_item() {
                        if idx == 0 {
                            status.set_text("内置行为不可删除，请用上方下拉框修改");
                        } else if idx <= st.rows.len() {
                            st.rows.remove(idx - 1);
                            refresh_list(&list, &st.rows, current_tap(&shared));
                            status.set_text(&apply_status(&shared, &st.rows, "已删除"));
                        }
                    } else {
                        status.set_text("请先在列表中选中一行");
                    }
                } else if handle == reset_btn {
                    let mut st = state.borrow_mut();
                    st.rows = mapping::default_mappings();
                    refresh_list(&list, &st.rows, current_tap(&shared));
                    status.set_text(&apply_status(&shared, &st.rows, "已恢复默认键位"));
                } else if handle == close_btn {
                    nwg::stop_thread_dispatch();
                }
            }
            Event::OnComboxBoxSelection => {
                if handle == tap_combo {
                    let tap = match tap_combo.selection() {
                        Some(1) => mapping::TapAction::Backspace,
                        Some(2) => mapping::TapAction::None,
                        _ => mapping::TapAction::Esc,
                    };
                    *shared
                        .tap_action
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = tap;
                    let st = state.borrow();
                    refresh_list(&list, &st.rows, tap);
                    status.set_text(&apply_status(&shared, &st.rows, "已更新 Caps 单击行为"));
                } else if handle == kb_combo {
                    // 索引 0 = 全部键盘；其余 = 对应探测到的硬件 ID。
                    // （"当前不在线"的尾项不映射回任何设备——保持原配置不动）
                    let new_ids: Vec<String> = match kb_combo.selection() {
                        Some(i) if (1..=kb_devices.len()).contains(&i) => {
                            vec![kb_devices[i - 1].1.clone()]
                        }
                        _ => Vec::new(),
                    };
                    *shared
                        .keyboards
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = new_ids;
                    let st = state.borrow();
                    let msg = if kb_devices.is_empty() {
                        "已更新生效键盘".to_string()
                    } else {
                        "已更新生效键盘（重启 nuna 后生效，仅驱动模式）".to_string()
                    };
                    status.set_text(&apply_status(&shared, &st.rows, &msg));
                }
            }
            Event::OnTimerTick => {
                if handle == timer {
                    // 轮询采集结果通道
                    let slot = state.borrow().capturing;
                    if let Some(slot) = slot
                        && let Ok(msg) = shared.capture_rx.try_recv() {
                            let mut st = state.borrow_mut();
                            st.capturing = None;
                            // 采集结束：恢复按钮状态
                            cap_src_btn.set_text("采集");
                            cap_dst_btn.set_text("采集");
                            cap_src_btn.set_enabled(true);
                            cap_dst_btn.set_enabled(true);
                            match msg {
                                CaptureMsg::Combo { mods, code, ext } => {
                                    let c = Combo { mods, code, ext };
                                    match slot {
                                        Slot::Src => {
                                            st.src = Some(c);
                                            src_txt.set_text(&c.display());
                                        }
                                        Slot::Dst => {
                                            st.dst = Some(c);
                                            dst_txt.set_text(&c.display());
                                        }
                                    }
                                    update_hint(&hint, st.src, st.dst);
                                    status.set_text("采集完成");
                                }
                                CaptureMsg::Cancelled => {
                                    status.set_text("已取消采集");
                                }
                            }
                        }
                }
            }
            Event::OnWindowClose
                if handle == window => {
                    nwg::stop_thread_dispatch();
                }
            _ => {}
        }
    });

    nwg::dispatch_thread_events();
    nwg::unbind_event_handler(&handler);
    if let Ok(h) = ui_hook {
        // SAFETY: 句柄来自 SetWindowsHookExW 且未卸载过（此处为唯一卸载点）
        unsafe {
            let _ = UnhookWindowsHookEx(h);
        }
    }
    UI_SHARED.with(|s| *s.borrow_mut() = None);
    restore_lock_toggles(&lock_state);
    Ok(())
}

/// 锁定键状态快照与还原：失明期采集会透传切换大写/数字/滚动锁定，
/// 退出配置窗口时还原为进入前的状态，免去用户手动归置
fn record_lock_toggles() -> [(u16, bool); 3] {
    fn on(vk: u16) -> bool {
        // SAFETY: 无副作用参数，仅读取本线程消息队列视角的键位开关态
        unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState(i32::from(vk)) & 1 != 0 }
    }
    [
        (VK_CAPITAL.0, on(VK_CAPITAL.0)),
        (VK_NUMLOCK.0, on(VK_NUMLOCK.0)),
        (VK_SCROLL.0, on(VK_SCROLL.0)),
    ]
}

/// 把与快照不一致的锁定键切换回进入前状态（注入一次点按；
/// 注入事件带 `LLKHF_INJECTED`，本程序钩子按设计放行、不会触发映射）
fn restore_lock_toggles(before: &[(u16, bool); 3]) {
    for &(vk, was_on) in before {
        // SAFETY: 无副作用参数，仅读取键位开关态
        let now_on =
            unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState(i32::from(vk)) & 1 }
                != 0;
        if now_on != was_on {
            inject_toggle_tap(vk);
            log::info!("[锁定键还原] vk={vk:#04x} 还原为 {was_on}");
        }
    }
}

/// 注入一次锁定键点按（按下+抬起）。VK 模式注入对切换键最可靠；
/// `NumLock` 需要 `EXTENDEDKEY`（E0 前缀语义）
fn inject_toggle_tap(vk: u16) {
    use windows::Win32::UI::Input::KeyboardAndMouse::KEYBD_EVENT_FLAGS;
    let mk = |up: bool| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: 0,
                dwFlags: {
                    let mut f = KEYBD_EVENT_FLAGS::default();
                    if up {
                        f |= KEYEVENTF_KEYUP;
                    }
                    if vk == VK_NUMLOCK.0 {
                        f |= KEYEVENTF_EXTENDEDKEY;
                    }
                    f
                },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let inputs = [mk(false), mk(true)];
    let cb = i32::try_from(std::mem::size_of::<INPUT>()).expect("INPUT 大小必在 i32 范围内");
    // SAFETY: inputs 为合法 INPUT 切片，cbSize 为单个结构体大小（SendInput 约定）
    let sent = unsafe { SendInput(&inputs, cb) };
    if sent != 2 {
        log::error!("[锁定键还原] 注入 vk={vk:#04x} 失败（返回 {sent}）");
    }
}

/// 为配置窗口设置标题栏/任务栏图标（nwg 窗口默认无图标，用户反馈缺失）。
/// 内嵌 nuna.ico 释放到临时目录后 `LoadImageW` 加载，大小图标各设一次
#[expect(
    clippy::as_conversions,
    reason = "WPARAM/LPARAM 承载系统句柄/常量的宽度转换，值域由 Win32 消息约定保证"
)]
fn set_window_icons(window: &nwg::Window) {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_DEFAULTSIZE, LR_LOADFROMFILE, LoadImageW,
        SendMessageW, WM_SETICON,
    };
    let Some(raw) = window.handle.hwnd() else {
        return;
    };
    let hwnd = HWND(raw.cast::<core::ffi::c_void>());
    let path = std::env::temp_dir().join("nuna-window-icon.ico");
    if std::fs::write(&path, crate::tray::ICON_BYTES).is_err() {
        log::warn!("[窗口图标] 释放临时图标文件失败");
        return;
    }
    let wide: Vec<u16> = path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    for which in [ICON_SMALL, ICON_BIG] {
        // SAFETY: wide 以 NUL 结尾且调用期间存活；文件刚写入成功
        let h = unsafe {
            LoadImageW(
                None,
                PCWSTR::from_raw(wide.as_ptr()),
                IMAGE_ICON,
                0,
                0,
                LR_LOADFROMFILE | LR_DEFAULTSIZE,
            )
        };
        let Ok(h) = h else {
            log::warn!("[窗口图标] LoadImageW 失败");
            return;
        };
        // SAFETY: hwnd 来自本窗口句柄，h 为刚加载的合法图标句柄
        unsafe {
            SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(which as usize)),
                Some(LPARAM(h.0 as isize)),
            );
        }
    }
    log::info!("[窗口图标] 已设置标题栏/任务栏图标");
}

/// 保存映射表到 config.json 并即时替换拦截线程正在使用的表。
/// v0.1.2-test.2 起"添加/删除/恢复默认"都自动生效——此前仅在点"保存并应用"
/// 时才替换，用户添加后实测不生效（反馈 #2）
fn apply_now(shared: &AppShared, rows: &[KeyMapping]) -> Result<usize, String> {
    let n = rows.len();
    let tap = *shared
        .tap_action
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let keyboards = shared
        .keyboards
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    mapping::save_config(rows, tap, &keyboards).map_err(|e| e.to_string())?;
    (*shared
        .mappings
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner))
        .clone_from(&rows.to_vec());
    Ok(n)
}

/// 硬件 ID 的短展示名：提取 `VID_xxxx`/`PID_xxxx`（找不到则截断前 20 字符），
/// 例如 `HID\VID_046D&PID_C31C&...` → `VID_046D PID_C31C`
fn short_kb_name(hw: &str) -> String {
    let upper = hw.to_uppercase();
    let grab = |tag: &str| -> Option<String> {
        let i = upper.find(tag)?;
        upper.get(i..i + 8).map(std::string::ToString::to_string)
    };
    match (grab("VID_"), grab("PID_")) {
        (Some(v), Some(p)) => format!("{v} {p}"),
        _ => upper.chars().take(20).collect(),
    }
}

/// 当前 Caps 单击行为（共享态快照）
fn current_tap(shared: &AppShared) -> mapping::TapAction {
    *shared
        .tap_action
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `apply_now` 的状态栏文案（成功带条数，失败带原因）
fn apply_status(shared: &AppShared, rows: &[KeyMapping], action: &str) -> String {
    match apply_now(shared, rows) {
        Ok(n) => format!("{action}并生效，共 {n} 条映射"),
        Err(e) => format!("保存失败：{e}"),
    }
}

/// 同源重复映射确认框：返回 true=用本次采集覆盖原映射，false=放弃本次添加
fn ask_overwrite(src_display: &str, existing_dst: &str) -> bool {
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }
    let text = format!(
        "原始键位「{src_display}」已有映射（→ {existing_dst}）。\n\n\
         是：用本次采集的映射覆盖\n\
         否：放弃本次添加"
    );
    let (text, title) = (wide(&text), wide("nuna 重复映射"));
    // SAFETY: UTF-16 缓冲区以 NUL 结尾（wide() 保证），且在调用期间保持存活
    unsafe {
        MessageBoxW(
            None,
            PCWSTR::from_raw(text.as_ptr()),
            PCWSTR::from_raw(title.as_ptr()),
            MB_YESNO | MB_ICONQUESTION,
        ) == IDYES
    }
}

/// 重建列表内容（两列：原始键位 / 映射为）
fn refresh_list(list: &nwg::ListView, rows: &[KeyMapping], tap: mapping::TapAction) {
    list.clear();
    // 首行为内置行为展示（Caps 单击），只读不可删——列表行 0 = 内置行，
    // 用户映射从行 1 开始（删除/选中处理时做对应偏移）
    list.insert_item("Caps 单击（内置）");
    list.insert_item(nwg::InsertListViewItem {
        index: Some(0),
        column_index: 1,
        text: Some(tap.display().to_string()),
        ..Default::default()
    });
    for m in rows {
        // 行号 = 追加前长度（insert_item(&str) 追加到列表末尾、落在第 0 列）
        let row = i32::try_from(list.len()).expect("映射条数必在 i32 范围内");
        list.insert_item(m.src_display().as_str());
        list.insert_item(nwg::InsertListViewItem {
            index: Some(row),
            column_index: 1,
            text: Some(m.dst_display()),
            ..Default::default()
        });
    }
}

use crate::AppShared;
use anyhow::Result;
use crossbeam_channel::Sender;
use std::sync::Arc;
use tao::event::Event;
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tray_icon::menu::{AboutMetadata, CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{TrayIconBuilder, TrayIconEvent};

/// 关于对话框里的版本说明。
/// muda 在 Windows 上把 comments 渲染为版本行之后的独立多行文本块
const VERSION_NOTES: &str = "CapsLock 增强小工具

版本说明：
v0.1.3
· 修复：多版本共存时「开机启动」误报已启用——勾选态现在校验
  Run 键指向当前运行的 exe，旧版本残留条目如实显示未启用；
  重新勾选一次即可把开机自启指向本版本

v0.1.2
· 双模式输入引擎：默认系统键盘钩子（免驱动、免管理员）；
  检测到 Interception 驱动时自动切换驱动模式——远程桌面/UU远程、
  管理员权限窗口等钩子覆盖不到的场景恢复映射能力
· 托盘菜单新增「安装全场景驱动」：一键安装并引导重启进入驱动模式
· 采集可靠性：改走焦点窗口消息通道，全局钩子失明不再影响录入；
  钩子看门狗每秒自检、失明自动重装
· 修复：失明残留导致的映射为误带 Caps、关窗后 Caps 卡住、
  空格变退格；添加映射需手动保存才生效的问题
· 按键配置：添加/删除/恢复默认即时生效；同源重复弹窗询问覆盖；
  退出窗口自动还原大写/数字/滚动锁定；新增「Caps 单击」下拉框
  （Esc/退格/无），内置行为在列表首行展示

v0.1.1
· 改用系统键盘钩子（WH_KEYBOARD_LL）：免驱动、免管理员、解压即用
· 修复 USB 鼠标热插拔后失灵的问题（v0.1.0 打包驱动的缺陷）
· 托盘新增「开机启动」开关与「清理驱动残留」

v0.1.0
· 首个版本：CapsLock 组合键映射（Interception 驱动方案）";

#[derive(Debug)]
enum UserEvent {
    TrayIconEvent(TrayIconEvent),
    MenuEvent(MenuEvent),
}

/// 初始化系统托盘（阻塞运行事件循环，用户点退出后返回）
#[expect(
    clippy::too_many_lines,
    reason = "托盘构建：菜单项声明与事件分支按菜单结构成对出现，拆分会割裂构建流程（与 run_ui 同例）"
)]
pub fn init_tray(exit_tx: Sender<()>, shared: Arc<AppShared>) -> Result<()> {
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();

    // set a tray event handler that forwards the event and wakes up the event loop
    let proxy = event_loop.create_proxy();
    TrayIconEvent::set_event_handler(Some(move |event| {
        proxy
            .send_event(UserEvent::TrayIconEvent(event))
            .expect("TrayIconEvent接收失败");
    }));
    // set a menu event handler that forwards the event and wakes up the event loop
    let proxy = event_loop.create_proxy();
    MenuEvent::set_event_handler(Some(move |event| {
        proxy
            .send_event(UserEvent::MenuEvent(event))
            .expect("MenuEvent接收失败");
    }));

    // 创建菜单（工业实用风分组：状态 → 高频操作 → 开关 → 驱动 → 其余 → 退出）
    let tray_menu = Menu::new();
    // 状态标识（禁用项 = 纯展示）：驱动模式 ● / 钩子模式 ○
    let mode_i = MenuItem::with_id(
        "mode",
        if crate::driver_mode_active() {
            "● 驱动模式（全场景生效）"
        } else {
            "○ 钩子模式（免驱动）"
        },
        false, // 禁用：仅作状态展示，不可点击
        None,
    );
    let config_i = MenuItem::with_id("config", "按键配置…", true, None);
    // 勾选态与注册表实际状态同步；切换后若写注册表失败会回滚勾选
    let autostart_i = CheckMenuItem::with_id(
        "autostart",
        "开机启动",
        true,
        crate::autostart::is_enabled(),
        None,
    );
    let install_driver_i = MenuItem::with_id(
        "install_driver",
        if crate::driver_mode_active() {
            "重装全场景驱动…"
        } else {
            "安装全场景驱动…（远程/管理员窗口）"
        },
        true,
        None,
    );
    let cleanup_i = MenuItem::with_id("cleanup", "清理驱动残留", true, None);
    let update_i = MenuItem::with_id("update", "检查更新…", true, None);
    let quit_i = MenuItem::with_id("quit", "退出", true, None);
    tray_menu.append_items(&[
        &mode_i,
        &PredefinedMenuItem::separator(),
        &config_i,
        &PredefinedMenuItem::separator(),
        &autostart_i,
        &PredefinedMenuItem::separator(),
        &install_driver_i,
        &cleanup_i,
        &PredefinedMenuItem::separator(),
        &update_i,
        &PredefinedMenuItem::about(
            Some("关于nuna"),
            Some(AboutMetadata {
                name: Some("nuna小程序".to_string()),
                // 与 Cargo.toml 的 version 自动同步，发版只改一处
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
                comments: Some(VERSION_NOTES.to_string()),
                authors: Some(vec!["Nuna".to_string()]),
                ..Default::default()
            }),
        ),
        &PredefinedMenuItem::separator(),
        &quit_i,
    ])?;

    let mut tray_icon = None;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::NewEvents(tao::event::StartCause::Init) => {
                let icon = load_icon();

                // We create the icon once the event loop is actually running
                // to prevent issues like https://github.com/tauri-apps/tray-icon/issues/90
                tray_icon = Some(
                    TrayIconBuilder::new()
                        .with_menu(Box::new(tray_menu.clone()))
                        .with_tooltip("nuna - CapsLock增强小工具")
                        .with_icon(icon)
                        .build()
                        .expect("托盘图标创建失败（图标已内嵌且事件循环已启动）"),
                );
            }

            Event::UserEvent(UserEvent::TrayIconEvent(event)) => {
                log::debug!("{event:?}");
            }

            Event::UserEvent(UserEvent::MenuEvent(event)) => {
                log::debug!("{event:?}");
                if event.id == quit_i.id() {
                    tray_icon.take();
                    // 通知驱动后端线程收尾（钩子模式由 main 退出时直接通知）
                    let _ = exit_tx.send(());
                    *control_flow = ControlFlow::Exit;
                } else if event.id == config_i.id() {
                    // 打开按键映射配置窗口（独立线程，重复点击不会重复开窗）
                    crate::config_ui::open(
                        std::sync::Arc::clone(&shared),
                        crate::config_ui::OpenMode::Normal,
                    );
                } else if event.id == autostart_i.id() {
                    // 菜单已先行翻转勾选态，这里按新状态写注册表；失败则回滚勾选
                    let checked = autostart_i.is_checked();
                    let result = if checked {
                        crate::autostart::enable()
                    } else {
                        crate::autostart::disable()
                    };
                    match result {
                        Ok(()) => log::info!("开机启动已{}", if checked { "启用" } else { "禁用" }),
                        Err(e) => {
                            log::error!("切换开机启动失败: {e}");
                            autostart_i.set_checked(!checked);
                        }
                    }
                } else if event.id == install_driver_i.id() {
                    // 流程含确认弹窗 + UAC + 等安装器 + 结果弹窗，放独立线程避免卡住托盘
                    std::thread::spawn(crate::driver_setup::install_flow);
                } else if event.id == cleanup_i.id() {
                    // 流程含确认弹窗 + UAC + 等子进程 + 结果弹窗，放独立线程避免卡住托盘
                    std::thread::spawn(crate::cleanup::cleanup_flow);
                } else if event.id == update_i.id() {
                    // 含联网等待与结果弹窗，放独立线程避免卡住托盘
                    std::thread::spawn(crate::update::check_flow);
                }
            }

            _ => {}
        }
    })
}

/// 内嵌的应用图标字节（托盘与配置窗口标题栏共用）
/// nuna.ico 由 `examples/gen_icon.rs` 生成（Windows 托盘风格的简化键帽+⇪ 箭头），
/// 改设计后重跑该 example 即可，无需外部绘图工具。
pub(crate) const ICON_BYTES: &[u8] = include_bytes!("../../assets/nuna.ico");

/// 加载自定义托盘图标
/// 图标内嵌进二进制，避免依赖编译期绝对路径（CI 上编译的 `CARGO_MANIFEST_DIR`
/// 在用户机器上不存在，曾导致托盘初始化 panic 后整个程序 0xC0000409 闪退）。
fn load_icon() -> tray_icon::Icon {
    let (icon_rgba, icon_width, icon_height) = {
        let image = image::load_from_memory(ICON_BYTES)
            .expect("Failed to decode embedded icon")
            .into_rgba8();
        let (width, height) = image.dimensions();
        let rgba = image.into_raw();
        (rgba, width, height)
    };
    tray_icon::Icon::from_rgba(icon_rgba, icon_width, icon_height).expect("Failed to open icon")
}

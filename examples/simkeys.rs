//! 按键注入器（自动化冒烟测试用）：按序注入扫描码事件，模拟一次组合键操作。
//! 注入走 `SendInput` 扫描码模式（与 nuna 引擎/配置的扫描码语义一致）。
//!
//! 用法：cargo run --release --example simkeys -- 0x3a:0:down 0x23:0:down 0x23:0:up 0x3a:0:up
//! 每个参数为 `扫描码:扩展位:down|up`，事件间隔 60ms。
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
    KEYEVENTF_SCANCODE, VIRTUAL_KEY,
};

/// 单个事件描述：扫描码 + 扩展位 + 按下/抬起
struct Ev {
    code: u16,
    ext: bool,
    up: bool,
}

fn parse(spec: &str) -> Option<Ev> {
    let mut parts = spec.split(':');
    let code = u16::from_str_radix(parts.next()?.trim_start_matches("0x"), 16).ok()?;
    let ext = parts.next()? == "1";
    let up = match parts.next()? {
        "up" => true,
        "down" => false,
        _ => return None,
    };
    Some(Ev { code, ext, up })
}

fn to_input(e: &Ev) -> INPUT {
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

fn main() {
    let mut evs = Vec::new();
    for arg in std::env::args().skip(1) {
        if let Some(e) = parse(&arg) {
            evs.push(e);
        } else {
            eprintln!("无法解析事件参数: {arg}（格式 扫描码:扩展位:down|up）");
            std::process::exit(2);
        }
    }
    if evs.is_empty() {
        eprintln!("用法: simkeys 0x3a:0:down 0x23:0:down 0x23:0:up 0x3a:0:up");
        std::process::exit(2);
    }

    for e in &evs {
        let inputs = [to_input(e)];
        let cb = i32::try_from(std::mem::size_of::<INPUT>()).expect("INPUT 大小必在 i32 范围内");
        // SAFETY: inputs 为合法 INPUT 切片，cbSize 为单个结构体大小（SendInput 约定）
        let sent = unsafe { SendInput(&inputs, cb) };
        if sent != 1 {
            eprintln!("SendInput 失败: 事件 {:#04x} up={}", e.code, e.up);
            std::process::exit(1);
        }
        std::thread::sleep(std::time::Duration::from_millis(60));
    }
    println!("已注入 {} 个事件", evs.len());
}

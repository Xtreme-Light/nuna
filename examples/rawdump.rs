//! 驱动层原始扫描码转储：独立打开一个 interception 上下文，打印收到的每个键盘
//! stroke 的 (code, state)，用于诊断键盘怪癖（如 Caps 带 E0 前缀）。
//! 用法：cargo run --release --example rawdump [秒数]
use kanata_interception as ic;

fn main() {
    let secs: u64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(8);
    let ctx = ic::Interception::new().expect("未找到 interception 驱动");
    ctx.set_filter(ic::is_keyboard, ic::Filter::KeyFilter(ic::KeyFilter::all()));
    let mut strokes = [ic::Stroke::Keyboard {
        code: ic::ScanCode::Esc,
        state: ic::KeyState::empty(),
        information: 0,
    }; 32];
    println!("rawdump: 监听 {secs} 秒…");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    while std::time::Instant::now() < deadline {
        let dev = ctx.wait_with_timeout(std::time::Duration::from_millis(50));
        if dev > 0 {
            let n = usize::try_from(ctx.receive(dev, &mut strokes)).expect("receive 返回非负数量");
            for s in &strokes[..n] {
                if let ic::Stroke::Keyboard { code, state, information } = s {
                    // SAFETY 无关：诊断工具，ScanCode 枚举判别值即扫描码
                    #[expect(clippy::as_conversions, reason = "ScanCode 枚举判别值即扫描码，诊断工具既定表达")]
                    let code_u16 = *code as u16;
                    println!(
                        "code={code_u16:#06x} state={:#06x} up={} e0={} info={}",
                        state.bits(),
                        state.contains(ic::KeyState::UP),
                        state.contains(ic::KeyState::E0),
                        information,
                    );
                }
            }
        }
    }
    println!("rawdump 结束");
}

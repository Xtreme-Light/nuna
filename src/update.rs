//! 检查更新：查询 GitHub Releases 的 latest 标签并与当前版本比较。
//! 手动入口在托盘菜单「检查更新...」；启动后另有静默自动检查
//! （仅发现新版本才弹窗，失败只记日志——不打扰）。

use windows::core::PCWSTR;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, IDYES, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK, MB_YESNO, SW_SHOWNORMAL,
};

/// Releases 地址（检查更新/下载入口共用）
pub const RELEASES_URL: &str = "https://github.com/Xtreme-Light/nuna/releases/latest";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn msg_box(text: &str, title: &str, flags: windows::Win32::UI::WindowsAndMessaging::MESSAGEBOX_STYLE) -> i32 {
    let (text, title) = (wide(text), wide(title));
    // SAFETY: UTF-16 缓冲区以 NUL 结尾（wide() 保证），且在调用期间保持存活
    unsafe {
        MessageBoxW(
            None,
            PCWSTR::from_raw(text.as_ptr()),
            PCWSTR::from_raw(title.as_ptr()),
            flags,
        )
        .0
    }
}

/// GitHub Releases latest 接口返回体的最小解析结构
#[derive(serde::Deserialize)]
struct Latest {
    tag_name: String,
}

/// 查询 GitHub Releases 最新版本标签（形如 `v0.1.3`）
fn latest_tag() -> Result<String, String> {
    // 10 秒超时：慢网/无网时快速失败，不挂着线程
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(10))
        .build();
    let resp = agent
        .get("https://api.github.com/repos/Xtreme-Light/nuna/releases/latest")
        // GitHub API 要求 User-Agent
        .set("User-Agent", "nuna-update-check")
        .call()
        .map_err(|e| format!("网络请求失败: {e}"))?;
    let latest: Latest = resp
        .into_json()
        .map_err(|e| format!("解析版本信息失败: {e}"))?;
    Ok(latest.tag_name)
}

/// 解析 `vX.Y.Z` 形式的版本标签；无法解析返回 None
fn parse_version(tag: &str) -> Option<(u64, u64, u64)> {
    let nums: Vec<&str> = tag.trim_start_matches('v').split('.').collect();
    if nums.len() != 3 {
        return None;
    }
    Some((
        nums[0].parse().ok()?,
        nums[1].parse().ok()?,
        nums[2].parse().ok()?,
    ))
}

/// 远端标签是否比当前版本新（任一侧无法解析时退化为不等即"新"，
/// 宁可多提示一次下载页，也不静默漏掉更新）
pub fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(l), Some(c)) => l > c,
        _ => latest.trim_start_matches('v') != current.trim_start_matches('v'),
    }
}

/// 用默认浏览器打开 Releases 页面
fn open_releases_page() {
    let url = wide(RELEASES_URL);
    // SAFETY: 常量 URL 的 UTF-16 缓冲区以 NUL 结尾且调用期间存活
    unsafe {
        let _ = ShellExecuteW(None, None, PCWSTR::from_raw(url.as_ptr()), None, None, SW_SHOWNORMAL);
    }
}

/// 托盘「检查更新...」：联网检查并弹窗告知结果（阻塞线程里跑）
pub fn check_flow() {
    let current = env!("CARGO_PKG_VERSION");
    match latest_tag() {
        Ok(tag) if is_newer(&tag, current) => {
            let go = msg_box(
                &format!("发现新版本 {tag}（当前 v{current}）。\n\n前往下载页？"),
                "nuna 检查更新",
                MB_YESNO | MB_ICONQUESTION,
            ) == IDYES.0;
            if go {
                open_releases_page();
            }
        }
        Ok(tag) => {
            let _ = msg_box(
                &format!("已是最新版本（v{current}，线上 {tag}）。"),
                "nuna 检查更新",
                MB_OK | MB_ICONINFORMATION,
            );
        }
        Err(e) => {
            let _ = msg_box(
                &format!("检查更新失败：{e}\n\n可稍后重试，或到 GitHub Releases 页面手动查看。"),
                "nuna 检查更新",
                MB_OK | MB_ICONERROR,
            );
        }
    }
}

/// 启动后的静默自动检查（延迟 5 秒，仅发现新版本才弹窗；失败只记日志）
pub fn spawn_auto_check() {
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_secs(5));
        let current = env!("CARGO_PKG_VERSION");
        match latest_tag() {
            Ok(tag) if is_newer(&tag, current) => {
                log::info!("[检查更新] 发现新版本 {tag}（当前 v{current}）");
                let go = msg_box(
                    &format!("发现新版本 {tag}（当前 v{current}）。\n\n前往下载页？"),
                    "nuna 检查更新",
                    MB_YESNO | MB_ICONQUESTION,
                ) == IDYES.0;
                if go {
                    open_releases_page();
                }
            }
            Ok(tag) => log::info!("[检查更新] 已是最新版本（线上 {tag}）"),
            Err(e) => log::info!("[检查更新] 自动检查未完成：{e}"),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_comparison() {
        assert!(is_newer("v0.2.0", "v0.1.3"));
        assert!(is_newer("v0.1.4", "v0.1.3"));
        assert!(is_newer("v1.0.0", "v0.9.9"));
        assert!(!is_newer("v0.1.3", "v0.1.3"));
        assert!(!is_newer("v0.1.2", "v0.1.3"));
        assert!(!is_newer("v0.1.9", "v0.1.10"), "数字比较而非字符串比较");
    }

    #[test]
    fn unparseable_tags_fall_back_to_inequality() {
        assert!(is_newer("nightly-2026", "v0.1.3"), "无法解析且不等 => 视为有新版本");
        assert!(!is_newer("nightly", "nightly"), "无法解析但相等 => 无新版本");
    }
}

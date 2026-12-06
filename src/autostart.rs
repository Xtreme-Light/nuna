//! 开机自启：写当前用户 `HKCU\...\CurrentVersion\Run` 注册表键。
//! 用户级配置、无需管理员权限，与 v0.1.1「免驱动免提权、解压即用」的定位一致。

use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE};
use winreg::RegKey;

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE_NAME: &str = "nuna";

/// 是否已启用开机自启：Run 键里的 nuna 项必须指向**当前运行的 exe**
/// 才算启用。存在指向其它路径（旧版本目录）的条目时如实返回未启用——
/// 否则新版误报"已启用"，重启拉起的仍是旧版（多版本共存时的实测问题）
pub fn is_enabled() -> bool {
    let value = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(RUN_KEY, KEY_READ)
        .and_then(|key| key.get_value::<String, _>(VALUE_NAME));
    match value {
        Ok(command) => command_points_to_current_exe(&command),
        Err(_) => false,
    }
}

/// 比较 Run 键命令行是否指向当前 exe。
/// 去掉首尾引号后按 Windows 路径语义比较（大小写不敏感、斜杠归一）
fn command_points_to_current_exe(command: &str) -> bool {
    let stored = command.trim().trim_matches('"');
    match std::env::current_exe() {
        Ok(exe) => {
            let normalize = |p: &str| p.replace('/', "\\").to_lowercase();
            normalize(stored) == normalize(&exe.to_string_lossy())
        }
        Err(_) => false,
    }
}

/// 启用：把当前 exe 的绝对路径写进 Run 键（带引号，兼容含空格的路径）
pub fn enable() -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let command = format!("\"{}\"", exe.display());
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (key, _) = hkcu.create_subkey(RUN_KEY)?;
    key.set_value(VALUE_NAME, &command)
}

/// 禁用：删除 Run 键里的 nuna 项；项不存在视为成功（幂等）
pub fn disable() -> std::io::Result<()> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    match hkcu.open_subkey_with_flags(RUN_KEY, KEY_WRITE) {
        Ok(key) => match key.delete_value(VALUE_NAME) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 直接读写当前用户真实的 HKCU Run 键做往返验证（无权限要求），
    /// 结束时恢复进入测试前的状态
    #[test]
    fn enable_disable_roundtrip() {
        let originally_enabled = is_enabled();

        disable().expect("清理失败");
        assert!(!is_enabled(), "禁用后应检测为未启用");

        enable().expect("启用失败");
        assert!(is_enabled(), "启用后应检测为已启用（指向当前 exe）");
        // 写入的命令行必须是带引号的当前 exe 绝对路径
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let key = hkcu.open_subkey_with_flags(RUN_KEY, KEY_READ).unwrap();
        let value: String = key.get_value(VALUE_NAME).unwrap();
        let exe = std::env::current_exe().unwrap();
        assert_eq!(value, format!("\"{}\"", exe.display()));

        if originally_enabled {
            enable().expect("恢复启用状态失败");
        } else {
            disable().expect("恢复禁用状态失败");
        }
    }

    /// 指向其它路径（旧版本目录）的 Run 条目必须判定为未启用——
    /// 多版本共存时新版托盘不得误报"已启用"（实测问题）
    #[test]
    fn foreign_path_entry_is_not_enabled() {
        let original: Option<String> = RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(RUN_KEY, KEY_READ)
            .and_then(|key| key.get_value(VALUE_NAME))
            .ok();

        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let (key, _) = hkcu.create_subkey(RUN_KEY).unwrap();
        key.set_value(VALUE_NAME, &r#""C:\some\old\nuna.exe""#).unwrap();
        assert!(!is_enabled(), "指向旧版本路径的条目不得判定为已启用");

        // 恢复：有原值写回原值，否则删除（回到未启用）
        match original {
            Some(v) => {
                key.set_value(VALUE_NAME, &v).unwrap();
            }
            None => {
                let _ = key.delete_value(VALUE_NAME);
            }
        }
    }
}

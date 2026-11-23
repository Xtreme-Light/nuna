# nuna 会话交接文档（2026-11-18 更新）

> 2026-11-17 首次交接 → 2026-11-18 完成一轮修复与实测（见第二节）。
> 接力环境：Windows + MSVC 构建工具链 + Interception 驱动（本机均已就绪）。
> master 停在 `90f68e4`，**本轮全部改动未提交**（等物理键盘回归通过后一并提交推送）。

## 一、项目现状

- 仓库：`github.com:Xtreme-Light/nuna`，分支 master，HEAD `90f68e4`
- 功能：CapsLock 组合键增强工具。Interception 驱动层拦截 → 映射表变换注入 → 托盘常驻；SharpKeys 式按键采集配置
- 发布机制（`.github/workflows/release.yml`）：
  - push master（非 md/docs 改动）→ 构建，产物在 Actions Artifacts
  - push `v*` 标签 → 自动创建 GitHub Release 并附 zip
  - 支持 Actions 页面 `workflow_dispatch` 手动触发

### 模块结构

| 文件 | 职责 |
|---|---|
| `src/main.rs` | 入口；`AppShared` 共享状态；拦截引擎：映射表驱动 + DOWN/UP 严格配对（`InjectedKey`）+ 修饰键 flush + **采集会话（粘性修饰键 + 继承 held_mods）**；panic 弹窗钩子 |
| `src/mapping.rs` | 映射模型 `KeyMapping`；`M_*` 修饰键位常量；默认 17 条；`config.json` 读写；`combo_display` |
| `src/config_ui.rs` | 配置窗口（nwg 1.0.13，独立线程）：采集/列表(Detailed两列)/增删/恢复默认/保存并应用；**全局字体 Segoe UI 12px**；**动态关系预览 update_hint** |
| `src/driver_setup.rs` | **傻瓜式驱动安装**：内嵌 install-interception.exe（include_bytes），无驱动时弹窗→runas 提权安装→提示重启 |
| `src/tray/mod.rs` | tao 事件循环 + 托盘图标；菜单：按键配置 / 退出 |
| `build.rs` | embed-manifest 内嵌应用程序清单（comctl32 v6 + PerMonitorV2 + UTF-8），勿删 |
| `examples/rawdump.rs` | 驱动层原始扫描码转储（诊断工具，需 interception.dll 同目录） |
| `script/test_capture.ps1` | UIA 自动点采集+读文本框（注意：SendInput 不经过驱动层，测不了拦截路径） |
| `docs/ROADMAP.md` | 路线图（LLHOOK 双模式、一键安装器、远程兜底手动配键等） |

## 二、2026-11-18 已完成的修复（均已实测，待提交）

| # | 问题 | 根因 | 修复 | 状态 |
|---|---|---|---|---|
| 1 | 配置窗口"采集"无反应 | nwg `AnimationTimer` 默认 `active:false`，tick 从未触发 | `.active(true)` | ✅ 实测通过 |
| 2 | 配置窗口字体模糊 | exe 清单正常（RT_MANIFEST ID=1 含 permonitorv2，已验证）；真凶是 nwg 控件 `WM_SETFONT(NULL)` 回落 SYSTEM 光栅字体 | 窗口线程设全局 Segoe UI 12px | ✅ 无再诉模糊 |
| 3 | 采集 Caps+C 只显示 C | ①点按 Caps 松开后位被清（用户习惯：点按后停顿数秒再按主键）②会话不继承点按钮时已按住的修饰键 | 采集会话粘性集合：DOWN 置位 UP 不清 + 会话起点继承 held_mods | ✅ 实测显示 "Caps + C" |
| 4 | 列表只显示一列"原始键位" | nwg ListView 默认 `Simple` 样式，`insert_column` 静默无效、第二列文本不渲染 | builder 显式 `.list_style(Detailed)` + 两列各 300px | ✅ 已部署（用户未最终确认显示效果） |
| 5 | 驱动安装要手动敲命令 | install-interception.exe 内嵌 .sys，可整体打进 exe | `driver_setup.rs`：无驱动→弹窗→释放到 %TEMP%→runas `/install`→等待退出码→提示重启 | ✅ 端到端实测（Oblita 键盘/鼠标服务 RUNNING） |

附带改进：采集区提示行动态预览（`Caps + C → Ctrl + C`）；采集全链路日志（`[采集] 会话开始/修饰键/主键`，写 stdout）；打包 zip 同步更新。

## 三、剩余待办（下次会话，物理键盘环境）

- [ ] 列表两列显示效果最终确认（用户开窗看一眼）
- [ ] 添加→保存并应用→`config.json` 落盘→重启读回
- [ ] 采集期间按键完全被吞（Caps 不切换大小写锁定）
- [ ] 影子按键：caps+C 后先松 caps 再松 C；caps+方向移动中松 caps
- [ ] 真实修饰键映射（Ctrl+X→Home）抵消/恢复、任意松开顺序
- [ ] 全部通过后：提交推送（问题1/2 + 粘性采集 + Detailed列表 + driver_setup + ROADMAP + 本文档）

## 四、重要结论与环境（勿重复踩坑）

1. **本机环境已就绪**：MSVC(VS18 BuildTools) + rustup(stable-msvc) + RsProxy 镜像（`~/.cargo/config.toml`、`~/.bashrc`）；Interception 驱动已装（服务 `keyboard`/`mouse` RUNNING，勿重跑安装器）
2. **UU远程（网易）下 CapsLock 采集不到是客户端行为**：远程客户端对切换态键做状态同步，同步一致时不向远端发按键 → 驱动层收不到。普通键（C/Ctrl）走 VHF 虚拟键盘正常。**采集类测试必须在物理键盘直连时做**
3. **SendInput 不经过 Interception 驱动层**（win32k 软件注入在 class driver 之上）——自动化测试注入的键 nuna 看不到；驱动层取证用 `examples/rawdump.exe`（先停 nuna 避免双上下文争食）
4. Interception 多上下文会争抢事件：nuna 运行时 rawdump 可能收不到——诊断时先 taskkill nuna
5. 历史坑仍然有效：托盘图标已内嵌勿回退；`build.rs` 清单勿删；映射匹配是精确匹配（`src_mods == held_mods`）；影子按键 DOWN/UP 配对机制勿破坏（main.rs 注释）
6. 采集会话粘性语义：会话起点继承 held_mods + 会话内 DOWN 过即计入（UP 不清）；Esc 取消作废。`modifier_bit`：(0x3A,false)=Caps、右Ctrl/右Alt/Win=E0 扩展码
7. 网络：12334 本地代理时开时关；代理挂了走 443 直连（见 git status 命令记录）

## 五、提交索引（历史）

| 提交 | 内容 |
|---|---|
| `4f0f6a3` | 影子按键修复（DOWN/UP 配对、松 caps flush、左Ctrl去E0） |
| `c2e97f5` | 打包带 interception.dll；驱动缺失/重复启动弹窗提示 |
| `395bd42` | 托盘图标内嵌修复 CI 产物闪退；全局 panic 弹窗 |
| `676faed` | workflow 支持 v* 标签自动发版 |
| `2b751bd` | SharpKeys 式按键配置窗口 + 拦截引擎映射表化 |
| `32f5c9b` | workflow_dispatch 手动触发 |
| `548cc9f` | build.rs 内嵌清单修 GetWindowSubclass 启动失败 |
| `90f68e4` | 本交接文档首版 |

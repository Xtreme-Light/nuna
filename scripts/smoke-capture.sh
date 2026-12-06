#!/usr/bin/env bash
# 采集链路端到端冒烟测试：
#   1. 启动 nuna --test-capture（自动开配置窗并进入"原始键位"采集）
#   2. 聚焦配置窗口（后台进程不允许直接抢前台，用 AppActivate）
#   3. simkeys 注入 Caps+H（SendInput 扫描码，与本程序注入语义一致）
#   4. 断言日志出现「采集到组合: mods=0x0001 code=0x23」且走了窗口转发通道
# 依赖：target/release/nuna.exe、target/release/examples/simkeys.exe
set -u
cd "$(dirname "$0")/.."

LOG=run-capture-test.log
EXE=smoke_v0.1.2/nuna.exe
SIM=target/release/examples/simkeys.exe

fail() { echo "FAIL: $1"; [ -f "$LOG" ] && tail -25 "$LOG"; exit 1; }

# 清掉可能在跑的实例（单实例锁会挡住测试实例）
taskkill //IM nuna.exe //F >/dev/null 2>&1
sleep 1

# 1. 启动自测实例
"$EXE" --test-capture > "$LOG" 2>&1 &
NUNA_PID=$!

# 2. 等配置窗口就绪（线程域钩子装好前注入会丢）
for _ in $(seq 1 40); do
    grep -q "已自动进入原始键位采集" "$LOG" 2>/dev/null && break
    sleep 0.25
done
grep -q "已自动进入原始键位采集" "$LOG" || fail "配置窗口未能在 10 秒内进入采集状态"

# 3. 聚焦配置窗口（按 PID 激活，避免中文标题的编码问题）
powershell -NoProfile -Command "(New-Object -ComObject WScript.Shell).AppActivate($NUNA_PID)" >/dev/null
sleep 1

# 4. 注入 Caps+H，再补一对 Caps 用于把透传切换的大写灯复原
"$SIM" 0x3a:0:down 0x23:0:down 0x23:0:up 0x3a:0:up 0x3a:0:down 0x3a:0:up || fail "按键注入失败"
sleep 2

# 5. 断言：引擎记录了 Caps+H 组合
grep -q "采集到组合: mods=0x0001 code=0x23 ext=false" "$LOG" || fail "未采集到 Caps+H（期望 mods=0x0001 code=0x23）"

# 6. 断言：走的是窗口转发通道（注入键带 LLKHF_INJECTED，LL 钩子按设计放行，
#    由配置窗口线程域钩子转发——这正是失明期采集回退要覆盖的路径）
grep -q "\[窗口转发\] 采集事件 code=0x3a" "$LOG" || fail "按键未经窗口转发通道到达引擎"

echo "PASS: 采集端到端验证通过（窗口转发 -> 引擎 -> 组合上报）"
taskkill //IM nuna.exe //F >/dev/null 2>&1
exit 0

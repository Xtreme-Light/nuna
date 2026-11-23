# 采集功能自动化测试 v2：EnumWindows 按 PID 找配置窗口 → UIA FromHandle → 点采集 → 注入按键 → 读回
# 用法: powershell -File test_capture.ps1 <hold|tap>
param([Parameter(Mandatory=$true)][ValidateSet('hold','tap')][string]$Mode)

Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
Add-Type -TypeDefinition @'
using System;
using System.Text;
using System.Runtime.InteropServices;
public class WEnum2 {
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr p);
  public delegate bool EnumProc(IntPtr h, IntPtr p);
  [DllImport("user32.dll")] public static extern int GetWindowText(IntPtr h, StringBuilder sb, int n);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
}
'@
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public class KeyInj2 {
  [StructLayout(LayoutKind.Sequential)]
  public struct INPUT { public uint type; public ushort wVk, wScan; public uint dwFlags, time; public IntPtr dwExtraInfo; }
  [DllImport("user32.dll", SetLastError=true)]
  public static extern uint SendInput(uint n, INPUT[] inputs, int size);
  public const uint KEYEVENTF_KEYUP = 0x2, KEYEVENTF_SCANCODE = 0x8;
  public static void Key(ushort scan, bool up) {
    var i = new INPUT { type = 1, wScan = scan, dwFlags = KEYEVENTF_SCANCODE };
    if (up) i.dwFlags |= KEYEVENTF_KEYUP;
    SendInput(1, new INPUT[]{ i }, Marshal.SizeOf(typeof(INPUT)) );
  }
}
'@

# 找 nuna 进程的配置窗口
$npid = (Get-Process nuna -ErrorAction Stop).Id
$hwnd = [IntPtr]::Zero
$cb = { param($h, $p)
  $sb = New-Object System.Text.StringBuilder 256
  [void][WEnum2]::GetWindowText($h, $sb, 256)
  if ($sb.ToString() -eq 'nuna 按键映射配置') {
    $wpid = 0; [void][WEnum2]::GetWindowThreadProcessId($h, [ref]$wpid)
    if ($wpid -eq $script:npid) { $script:hwnd = $h }
  }
  $true
}
[WEnum2]::EnumWindows($cb, [IntPtr]::Zero) | Out-Null
if ($hwnd -eq [IntPtr]::Zero) { Write-Output 'FAIL: 配置窗口未打开'; exit 1 }

$win = [Windows.Automation.AutomationElement]::FromHandle($hwnd)
$btns = $win.FindAll([Windows.Automation.TreeScope]::Descendants, (New-Object Windows.Automation.PropertyCondition([Windows.Automation.AutomationElement]::NameProperty, '采集')))
if ($btns.Count -lt 1) { Write-Output 'FAIL: 找不到采集按钮'; exit 1 }
$null = $btns[0].GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
Start-Sleep -Milliseconds 400

if ($Mode -eq 'hold') {
  [KeyInj2]::Key(0x3A, $false); Start-Sleep -Milliseconds 150
  [KeyInj2]::Key(0x2E, $false); Start-Sleep -Milliseconds 150
  [KeyInj2]::Key(0x2E, $true);  Start-Sleep -Milliseconds 100
  [KeyInj2]::Key(0x3A, $true)
} else {
  [KeyInj2]::Key(0x3A, $false); Start-Sleep -Milliseconds 150
  [KeyInj2]::Key(0x3A, $true);  Start-Sleep -Milliseconds 150
  [KeyInj2]::Key(0x2E, $false); Start-Sleep -Milliseconds 150
  [KeyInj2]::Key(0x2E, $true)
}

Start-Sleep -Milliseconds 600
$edits = $win.FindAll([Windows.Automation.TreeScope]::Descendants, (New-Object Windows.Automation.PropertyCondition([Windows.Automation.AutomationElement]::ControlTypeProperty, [Windows.Automation.ControlType]::Edit)))
$txt = if ($edits.Count -ge 1) { $edits[0].Current.Name } else { '<无文本框>' }
Write-Output ("MODE={0} 采集结果: {1}" -f $Mode, $txt)

# 等配置窗口出现（EnumWindows方式）后自动跑 hold/tap 两组采集对照测试
Add-Type -TypeDefinition @'
using System;
using System.Text;
using System.Runtime.InteropServices;
public class WEnum3 {
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr p);
  public delegate bool EnumProc(IntPtr h, IntPtr p);
  [DllImport("user32.dll")] public static extern int GetWindowText(IntPtr h, StringBuilder sb, int n);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
}
'@
$npid = (Get-Process nuna -ErrorAction Stop).Id
$deadline = (Get-Date).AddSeconds(360)
$hwnd = [IntPtr]::Zero
while ($hwnd -eq [IntPtr]::Zero) {
  $cb = { param($h, $p)
    $sb = New-Object System.Text.StringBuilder 256
    [void][WEnum3]::GetWindowText($h, $sb, 256)
    if ($sb.ToString() -eq 'nuna 按键映射配置') {
      $wpid = 0; [void][WEnum3]::GetWindowThreadProcessId($h, [ref]$wpid)
      if ($wpid -eq $script:npid) { $script:hwnd = $h }
    }
    $true
  }
  [WEnum3]::EnumWindows($cb, [IntPtr]::Zero) | Out-Null
  if ($hwnd -ne [IntPtr]::Zero) { break }
  if ((Get-Date) -gt $deadline) { Write-Output 'TIMEOUT: 等待配置窗口超时'; exit 1 }
  Start-Sleep -Milliseconds 1500
}
Write-Output '窗口出现，1秒后开始测试...'
Start-Sleep -Seconds 1
$hold = & powershell -NoProfile -File "$PSScriptRoot\test_capture.ps1" hold
Start-Sleep -Milliseconds 800
$tap  = & powershell -NoProfile -File "$PSScriptRoot\test_capture.ps1" tap
Write-Output $hold
Write-Output $tap

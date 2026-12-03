# 列出指定进程的所有顶层窗口、可见性与位置。
# 注意：本程序的「隐藏」是屏幕外 + WS_EX_TOOLWINDOW，IsWindowVisible 会是 True，
# 需要用 rect 判断是否在屏幕外（-32000,-32000）。
# 用法: powershell -NoProfile -ExecutionPolicy Bypass -File scripts\check_windows.ps1 -TargetPid 1234
param([Parameter(Mandatory = $true)][int]$TargetPid)

Add-Type @"
using System;
using System.Text;
using System.Collections.Generic;
using System.Runtime.InteropServices;
public class WinEnum {
  public delegate bool EnumProc(IntPtr hWnd, IntPtr lParam);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr lParam);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint pid);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hWnd);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetClassName(IntPtr hWnd, StringBuilder s, int n);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetWindowText(IntPtr hWnd, StringBuilder s, int n);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out RECT r);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }

  public static List<string> Describe(uint targetPid) {
    var rows = new List<string>();
    EnumWindows(delegate(IntPtr hWnd, IntPtr lParam) {
      uint owner;
      GetWindowThreadProcessId(hWnd, out owner);
      if (owner == targetPid) {
        var cls = new StringBuilder(256);
        GetClassName(hWnd, cls, 256);
        var txt = new StringBuilder(256);
        GetWindowText(hWnd, txt, 256);
        RECT r;
        GetWindowRect(hWnd, out r);
        var offscreen = r.Right <= 0 || r.Bottom <= 0 || r.Left <= -10000 || r.Top <= -10000;
        rows.Add(String.Format("pid={0} visible={1} offscreen={2} rect=({3},{4})-({5},{6}) class={7} title={8}",
          owner, IsWindowVisible(hWnd), offscreen, r.Left, r.Top, r.Right, r.Bottom, cls, txt));
      }
      return true;
    }, IntPtr.Zero);
    return rows;
  }
}
"@

$rows = [WinEnum]::Describe([uint32]$TargetPid)
if ($rows.Count -eq 0) {
    Write-Output "pid=$TargetPid 没有任何顶层窗口"
} else {
    $rows | ForEach-Object { Write-Output $_ }
}

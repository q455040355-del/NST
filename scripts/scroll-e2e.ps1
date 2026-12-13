# 交互式验证：真实窗口 + 真实抓屏 + 真实滚轮，跑完整条滚动截图链路
# 用法：powershell -ExecutionPolicy Bypass -File scripts\scroll-e2e.ps1
$ErrorActionPreference = "Stop"

$root = Split-Path $PSScriptRoot -Parent
$exe  = Join-Path $root "target\release\netspeed.exe"
$text = Join-Path $env:TEMP "scroll-e2e.txt"
$shot = Join-Path $env:TEMP "scroll-e2e.png"
$log  = Join-Path $env:TEMP "netspeed-rs.log"

if (-not (Test-Path $exe)) { throw "先 cargo build --release -p netspeed-app" }

Add-Type @"
using System;using System.Runtime.InteropServices;
public class W {
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x,int y);
  [DllImport("user32.dll")] public static extern void mouse_event(uint f,int dx,int dy,int d,IntPtr e);
  [DllImport("user32.dll")] public static extern void keybd_event(byte vk,byte scan,uint f,IntPtr e);
  [DllImport("user32.dll")] public static extern IntPtr FindWindow(string cls,string name);
  [DllImport("user32.dll")] public static extern bool MoveWindow(IntPtr h,int x,int y,int w,int hh,bool r);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  public static void Click(int x,int y){ SetCursorPos(x,y); System.Threading.Thread.Sleep(120);
    mouse_event(0x0002,0,0,0,IntPtr.Zero); System.Threading.Thread.Sleep(80);
    mouse_event(0x0004,0,0,0,IntPtr.Zero); }
  public static void Drag(int x1,int y1,int x2,int y2){ SetCursorPos(x1,y1); System.Threading.Thread.Sleep(150);
    mouse_event(0x0002,0,0,0,IntPtr.Zero); System.Threading.Thread.Sleep(120);
    mouse_event(0x0001,x2-x1,y2-y1,0,IntPtr.Zero); System.Threading.Thread.Sleep(180);
    mouse_event(0x0004,0,0,0,IntPtr.Zero); }
  public static void Hotkey(){ // Ctrl+Shift+W
    keybd_event(0x11,0,0,IntPtr.Zero); keybd_event(0x10,0,0,IntPtr.Zero);
    keybd_event(0x57,0,0,IntPtr.Zero); System.Threading.Thread.Sleep(60);
    keybd_event(0x57,0,2,IntPtr.Zero); keybd_event(0x10,0,2,IntPtr.Zero); keybd_event(0x11,0,2,IntPtr.Zero); }
}
"@

# 1) 造 600 行内容：前 300 行**每行长得几乎一样**（最坏情况：只差 4 个数字），
#    后 300 行随机长度随机字符。两种都必须拼对——重复内容正是最容易拼错的地方。
$rand = [System.Random]::new(20261213)
$lines = @()
for ($i = 1; $i -le 300; $i++) {
    $lines += ("LINE {0:D4}  ------------------------------------------------------------  {0}" -f $i)
}
$alphabet = "abcdefghijklmnopqrstuvwxyz0123456789"
for ($i = 301; $i -le 600; $i++) {
    $len = $rand.Next(8, 90)
    $sb = ""
    for ($k = 0; $k -lt $len; $k++) { $sb += $alphabet[$rand.Next(0, $alphabet.Length)] }
    $lines += ("LINE {0:D4}  {1}" -f $i, $sb)
}
Set-Content -Path $text -Value $lines -Encoding UTF8

# 2) 停掉正在跑的面板（否则热键被老进程占着），启动新构建
Get-Process netspeed -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 500
if (Test-Path $log) { Remove-Item $log -Force }
Start-Process $exe -WorkingDirectory (Split-Path $exe)
Start-Sleep -Seconds 3

# 3) 打开记事本，摆到固定位置
Get-Process notepad -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Process notepad.exe $text
Start-Sleep -Seconds 2
$np = (Get-Process notepad | Select-Object -First 1).MainWindowHandle
[W]::MoveWindow($np, 100, 100, 820, 780, $true) | Out-Null
[W]::SetForegroundWindow($np) | Out-Null
Start-Sleep -Milliseconds 600

# 4) 滚动截图热键 → 框选 200,200 - 900,900
[W]::Hotkey()
Start-Sleep -Milliseconds 900
[W]::Drag(200, 200, 900, 900)
Start-Sleep -Seconds 2

# 5) 等自动滚到底（600 行 × 15px ≈ 9000px，每步约 0.8 屏 → 12 步左右）
Start-Sleep -Seconds 12

# 6) 点胶囊上的 ✓（chip 居中于选区、压在下沿：x=200+(700-300)/2，y=200+700-62-10）
$chipX = 400; $chipY = 200 + 700 - 62 - 10
[W]::Click($chipX + 300 - 26 - 46 + 13, $chipY + 31)
Start-Sleep -Seconds 2

# 7) 编辑窗里另存为
[W]::keybd_event(0x11, 0, 0, [IntPtr]::Zero)   # Ctrl
[W]::keybd_event(0x53, 0, 0, [IntPtr]::Zero)   # S
[W]::keybd_event(0x53, 0, 2, [IntPtr]::Zero)
[W]::keybd_event(0x11, 0, 2, [IntPtr]::Zero)
Start-Sleep -Milliseconds 900
if (Test-Path $shot) { Remove-Item $shot -Force }
Set-Clipboard -Value $shot
Start-Sleep -Milliseconds 200
[W]::keybd_event(0x11, 0, 0, [IntPtr]::Zero)
[W]::keybd_event(0x56, 0, 0, [IntPtr]::Zero)
[W]::keybd_event(0x56, 0, 2, [IntPtr]::Zero)
[W]::keybd_event(0x11, 0, 2, [IntPtr]::Zero)
Start-Sleep -Milliseconds 400
[W]::keybd_event(0x0D, 0, 0, [IntPtr]::Zero)
[W]::keybd_event(0x0D, 0, 2, [IntPtr]::Zero)
Start-Sleep -Seconds 2

# 8) 汇总
Write-Host ""
Write-Host "保存结果 : $(if (Test-Path $shot) { (Get-Item $shot).Length.ToString() + ' bytes' } else { '没有生成文件' })"
Write-Host "日志:" -ForegroundColor Cyan
if (Test-Path $log) { Get-Content $log | Select-String -Pattern "scroll:" | Select-Object -Last 25 }

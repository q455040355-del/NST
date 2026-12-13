# AGENTS.md — 给 AI / 新协作者的项目须知

这份文件只写「不知道就会踩坑」的东西。产品说明看 [README.md](README.md)，
从 Tools3000 抄了什么看 [docs/BORROWED-FROM-TOOLS3000.md](docs/BORROWED-FROM-TOOLS3000.md)。

## 构建与验证

工具链被 `rust-toolchain.toml` 钉在 `nightly-2026-09-08`（OCR 依赖要 `portable_simd`）。
本机 rustup 的 `default_host_tuple` 是 gnu，但工程用的是 msvc，直接跑 cargo 会去装错工具链；
显式指定即可：

```bash
RUSTUP_TOOLCHAIN=nightly-2026-09-08-x86_64-pc-windows-msvc cargo test --workspace
RUSTUP_TOOLCHAIN=nightly-2026-09-08-x86_64-pc-windows-msvc cargo build --release -p netspeed-app -p netspeed-viewer
```

- 没有网络时必须加 `--offline`（否则 cargo 会去更新索引然后卡住）。
- `update::tests::fetch_latest_release` 是唯一要联网的测试，离线环境用 `-- --skip fetch_latest_release`。
- UI 冒烟要真实桌面会话：`powershell -ExecutionPolicy Bypass -File scripts\smoke.ps1`。
- 发版走 `scripts\release.ps1`（打 tag → CI 出 zip + exe + `SHA256SUMS.txt`）。
  脚本会自己从 `rust-toolchain.toml` 补 `-x86_64-pc-windows-msvc`，不用手动 export。
- **`scripts\*.ps1` 必须带 UTF-8 BOM**：Windows PowerShell 5.1 没有 BOM 时按 ANSI 读，
  中文全变乱码、语法直接报错。用脚本改这些文件要记得补回 `EF BB BF`（编辑器/工具常会吃掉）。

## 结构

```
crates/core   纯逻辑 + Win32 采集，不依赖 UI（settings/ocr 缓存以外的状态都在这）
  paths.rs    数据目录（便携模式优先）
  settings.rs ini 读写（API Key 不在这里，走 secret.rs + secrets.dat）
  clip.rs     剪贴板历史 SQLite
  stats.rs    键鼠/应用统计
crates/app    单进程 Win32 自绘 UI（netspeed.exe）
  main.rs     窗口过程、热键、命令分发、冷路径 trim
  shot/       截图覆盖层 + 编辑窗
  scroll.rs   滚动长截图（SendInput 自动滚 + 多帧拼接 + 固定栏剥离 + 上下双向拼接）
  gifrec.rs   录屏（DXGI 采集 + Media Foundation 编码 + 自动运镜相机）
  clip_ui.rs  剪贴板历史弹窗 + 监听
  presenter.rs 双击 Ctrl 演示放大
  diag.rs     诊断信息导出（本地脱敏）
  settings_ui.rs  设置窗（自绘、固定坐标布局，改布局要和 hit_test 一起改）
crates/viewer 独立看图器（netspeed-view.exe，461 KB，PNG/JPG/BMP）
```

## 红线（改之前想清楚）

1. **热路径禁止 trim / 分配大块内存**：渲染循环、钩子回调、Timer、动画帧里不许调
   `trim_working_set()`，也不许每帧新建 DIB/字体（用缓存）。修剪只放在「窗口关闭 /
   编码完成 / 识别结束」这类冷路径上。
2. **关掉的功能必须真的不占资源**：关着的模块不注册热键、不起线程、不建库、不读文件。
   新功能默认关，开关走设置页底部「附加功能」或对应区块。
3. **配置写盘只走 `Settings::save()`**：它内部先写 `secrets.dat` 再原子替换 ini；
   直接 `fs::write(settings.ini)` 会绕开加密和原子性。
4. **不上传任何内容**：出站只有两条——更新检查、用户主动触发的翻译。新增联网功能必须在
   README 和诊断信息里写清楚，并默认关闭。
5. **自绘布局是固定坐标**：`layout()` 和 `hit_test()` 必须同步改，否则点击位置会错位。

## 风格

- 注释写「为什么」，不写「是什么」；踩过的坑（代码页、DPI、远控、WebView 无关）要留在注释里。
- 用户可见文案用中文，短句，别用营销腔。
- 新逻辑尽量写成纯函数并配单测；碰 Win32 的部分至少要有参数打包/边界/降级的测试。
- 提交信息沿用现有格式：`类型(范围): 一句话`。

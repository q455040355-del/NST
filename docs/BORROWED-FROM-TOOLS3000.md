# 从 Tools3000 抄了什么（以及哪里我们更好）

参照项目：[yuan278501381/Tools3000](https://github.com/yuan278501381/Tools3000)（C++20 + Rust + WebView2，
28 合一的 Windows 工具集，GPL-3.0）。它的工程体系比我们成熟，所以「能抄就抄」；
但它的形态（多进程、DLL 插件、Electron 级 UI）不适合我们，这部分明确不抄。

本文档是**对照表**：每条写清它们的做法、我们的决定、落在哪个文件。
下次再对照时，先看这里有没有已经抄过/明确拒绝过的，别重复讨论。

---

## 一、已经抄过来的

| 借鉴点 | Tools3000 的做法 | 我们的实现 | 位置 |
| :--- | :--- | :--- | :--- |
| 冷路径归还内存 | `trimWorkingSet()` 只在截图/录屏/OCR 收尾调用，热路径明令禁止 | 同一个红线 + 1 秒节流 | [main.rs](crates/app/src/main.rs) `trim_working_set` |
| 重型引擎按需 + 空闲卸载 | 搜索服务 `DEMAND_START`、引擎空闲回收 | OCR 会话复用，空闲 5 分钟析构并 trim | [ocr.rs](crates/app/src/ocr.rs) |
| 更新包完整性 | 下载 URL 白名单 + SHA256SUMS + Authenticode | 发布出 `SHA256SUMS.txt`，更新前强制核对，重定向显式放行 | [update.rs](crates/app/src/update.rs) / [release.yml](.github/workflows/release.yml) |
| 凭据不落明文 | DPAPI 存凭据，云备份再套 AES-256-GCM | `secrets.dat`（DPAPI），ini 里只留空值，老明文自动迁移 | [secret.rs](crates/core/src/secret.rs) |
| 便携模式 | `<app-dir>\data\` 优先于 `%LOCALAPPDATA%` | `portable.txt` 或 `data\` 存在即用，所有数据路径统一走 `data_dir()` | [paths.rs](crates/core/src/paths.rs) |
| 反馈/诊断包本地脱敏 | 10 条规则抹掉用户名/邮箱/IP/Key 后再导出 | 菜单「导出诊断信息…」，落盘前脱敏，单文件 txt | [diag.rs](crates/app/src/diag.rs) |
| 日志分级滚动 | 滚动日志 | 超 1 MB 滚成 `.log.1`（以前是直接删，现场也跟着没了） | `debug_log` |
| 剪贴板隐私边界 | 排除密码管理器 + 尊重 `ExcludeClipboardContentFromMonitorProcessing` | 前台 exe 黑名单 + 两个剪贴板「别记录」标记 | [clip_ui.rs](crates/app/src/clip_ui.rs) |
| 剪贴板持久化 | Rust 原子持久化引擎，重启不丢 | SQLite + 内容哈希去重 + 300 条上限 | [clip.rs](crates/core/src/clip.rs) |
| 快捷键冲突可见 | 设置里实时检测冲突 | 注册失败记原因，改键后当场弹窗说明 | `register_hotkeys` / `note_hotkey` |
| 区域快照复用 | `Shift+F1` 重复上次区域、区域预设 | `Shift+F1` 直接按上次选区再截一张 | [shot/mod.rs](crates/app/src/shot/mod.rs) |
| 智能滚动长截图 | 自动滚动（自适应步长保 20% 重叠）+ 上下固定栏剥离 + 多频带共识匹配 + 自动/手动无缝交接 + 触底驻留 | 同一套做法按我们的「行签名 + 像素核对」重写：`SendInput` 投真实滚轮（带 `NSTS` 标记）、按内容位移判断用户介入并让位、吸顶/悬浮条只保留一份、往上滚时前插且下行回来不重复 | [scroll.rs](crates/app/src/scroll.rs) |
| 自动运镜录屏 | Studio：点击聚焦缩放、弹簧跟随 | 采集层虚拟相机（1.5×、临界阻尼、死区） | [gifrec.rs](crates/app/src/gifrec.rs) |
| 双击 Ctrl 演示放大 | ZoomIt 式静态抓图放大、点击穿透 | 同一套思路 2.2×，轮询双击不装钩子 | [presenter.rs](crates/app/src/presenter.rs) |
| 轻量独立看图器 | <2 MB Rust + Direct2D 的 Picasa 复刻 | 461 KB Rust + GDI，PNG/JPG/BMP，右键菜单按需挂 | [crates/viewer](crates/viewer/src/main.rs) |
| 项目记忆 / AI 协作规则 | `.agents/PROJECT_MEMORY.md` + `rules/agent.md` | 精简版 [AGENTS.md](AGENTS.md) | 仓库根 |

## 二、抄了思路、但按我们的形态改造

| 点 | 它们 | 我们 | 为什么改 |
| :--- | :--- | :--- | :--- |
| UI 技术栈 | WebView2 + React 19（低频窗口 60s 空闲销毁） | 纯 Win32 + GDI 自绘 | 我们的卖点是「单 exe 10 MB、零 WebView」；引 WebView 等于自废优势 |
| 模块化 | C++ 宿主 + `Plugin_*.dll` + 独立服务进程 | 单进程 + 模块级原子开关 | 我们没有 28 个模块要隔离；单进程省掉 IPC 和会话隔离的一整层 |
| 内存策略 | 3 档可配 + 只读策略表 | 固定「按需建、空闲放」+ 收尾 trim | 面板常驻场景简单到这档就够，配置项多了反而增加理解成本 |
| 键鼠统计 | 低级钩子 + 按键回显 | Raw Input，不装钩子、不记内容 | 统计场景不需要拦输入；无钩子更安全也更快 |
| 多语言 | 16 语 UI + 20 语 README + i18n 门禁 | 先中文（英文 README 待做） | 我们还没到能维护 16 套语料的规模，先把功能做扎实 |

## 三、明确不抄

| 点 | 理由 |
| :--- | :--- |
| WebView2 / Electron 渲染 | 与「轻量单 exe」定位冲突，且我们 UI 全是自绘的性能敏感代码 |
| 三槽位匿名遥测网关 | 精巧但对我们这个体量只增加信任成本；我们保持「只有更新检查 + 用户主动触发的翻译」两条出站 |
| 28 合一的规模 | 我们定位是「任务栏监控 + 截图工具链」，摊薄焦点是它当前最大的隐患 |
| 1 MB 级的 PROJECT_MEMORY | 思路要，体量不要：几十行的 AGENTS.md 足够 |
| 云同步 / WebDAV / S3 备份 | 没到需要账号体系的阶段；便携模式 + 手动拷贝已经覆盖绝大多数诉求 |

## 四、还没抄（按性价比排序）

1. **多语言 UI（英文先行）** —— 会显著放大受众；需要把 `settings_ui` 里的中文字面量抽成表。
2. **QuickLook 式空格预览** —— 与截图/看图器天然衔接，但需要一套格式解码兜底。
3. **文本展开（Text Expander）** —— 需要全局键盘监听，和「不装钩子」的原则冲突，要单独论证。
4. **贴图增强**（8 向缩放 / 透明度 / 点击穿透 / 贴图自动 OCR）—— 我们已有贴图，补交互即可。
5. **配置导出/导入** —— 便携模式已覆盖一半，剩下的等有用户提再说。
6. **代码签名（SignPath 免费给 OSS）** —— 需要走一次申请流程，能消掉 SmartScreen 提示。

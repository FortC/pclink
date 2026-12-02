# PCLink

> 专为 Windows 局域网双机协作打造的原生 Rust 键鼠互通、共享剪切板与低延迟画面串流工具。

[![License](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Version](https://img.shields.io/badge/version-1.7.0-4A88FF.svg)](CHANGELOG.md)
[![Platform](https://img.shields.io/badge/platform-Windows%2010%2F11%20x64-lightgrey.svg)]()

当笔记本放在台式机显示器前（占据了原本外接键盘的位置）时，只需在两台电脑上同时运行 PCLink，即可用**笔记本键盘控制台式机**、用**台式机鼠标操控笔记本**，并在两台电脑间直接 `Ctrl+C / Ctrl+V` 共享文字、截图与文件，或在笔记本上低延迟串流游玩台式机画面。

## 功能特性

- **低延迟高刷键鼠互通**：基于 Windows Raw Input（`WM_INPUT`）与 100% 无锁底层钩子，主动突破 Windows 11 后台 15.6ms 节流（`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`），优先 `UDP 45680` 累计增量抗丢包传输，受防火墙拦截自动无感降级 `TCP_NODELAY` 隧道，兼容罗技等 1000Hz–8000Hz 鼠标；`WM_INPUT` 异常时 200ms 自动回退 `WH_MOUSE_LL` 捕获。
- **灵活外设交叉组合**：每台设备可独立开关「共享本机键盘」「共享本机鼠标」——例如笔记本关闭鼠标共享仅转发键盘、台式机开启鼠标共享，笔记本触控板光标始终保持可见。
- **多种快速切换方式**：
  - 屏幕边缘停留切换：支持可视化勾选上/下/左/右任意外边缘，停靠达到设定时长（默认 3.0 秒可调）自动切向另一台设备，附带不抢焦点的桌面悬浮进度条（OSD）。
  - 快捷键盲按：`Ctrl + Alt + 1/2`、`CapsLock + 1/2`（单按 CapsLock 仍正常切换大小写）、`Right Alt + 1/2`、自定义组合键录制及鼠标侧键 `X1 / X2`。
- **共享剪切板与跨机文件复制**：独立 `TCP 45681` 侧信道同步文字、系统/微信截图（`CF_DIB`）及资源管理器文件/文件夹（`CF_HDROP`），复制大文件不影响键鼠延迟。
- **硬件加速低延迟画面串流**：独立 `TCP 45682` 通道，全链路原生 GPU（DXGI 采集 → D3D11 NV12 缩放 → Media Foundation 硬件 H.264 编解码 → D3D11 SwapChain 渲染），支持 720p–原生分辨率、30/60 FPS、无边框全屏，无人观看时 0% GPU 占用。
- **防锁死与安全退出保障**：双端同步暂停/告别/复位状态，连接具备 `conn_id` 代际防僵尸驱逐与重连不劫持光标机制；支持键盘 `Ctrl + Alt + Shift + Esc` 及**纯鼠标中键快速连按 3 次**紧急解锁；退出与崩溃均自动卸载钩子并恢复光标显示。
- **灰度自动增量更新**：内置原生 WinHTTP + FastCDC 块级增量更新客户端，支持匿名分桶灰度放量、`stable` / `beta` 轨道切换、全量 SHA-256 校验及一键原子替换自动重启。

## 适用环境

- 操作系统：Windows 10 / Windows 11（x64）
- 网络环境：两台电脑处于同一局域网 / Wi-Fi（支持手动 IP 直连跨网段）
- 运行依赖：纯原生 Rust 编译，零外部运行库 / 零 FFmpeg 依赖

## 安装

### 方式一：运行安装包（推荐）

从 [GitHub Releases](https://github.com/FortC/pclink/releases) 或个人主页下载中心获取 `PCLink_Setup_v1.7.0.exe`，在台式机与笔记本上分别运行安装。安装向导会自动：
- 平滑关闭旧版运行中的进程并覆盖升级
- 配置 Windows 防火墙放行规则（`UDP 45678, 45680` / `TCP 45679, 45681, 45682`）
- 可选配置开机静默自启到系统托盘

### 方式二：从源码编译

需安装 Rust（MSVC 工具链，项目内置 `rust-toolchain.toml`）与 Windows 10/11 SDK：

```powershell
cargo test
cargo build --release
```

编译产物位于 `target\release\pclink.exe`；若已安装 Inno Setup 6，可执行 `ISCC.exe installer\pclink.iss` 生成安装包。

## 使用说明

### 1. 自动发现与配对

1. 在台式机与笔记本上分别启动 PCLink，确保两台设备在同一局域网且「配对口令」一致（默认 `pclink`）。
2. 两台设备会自动发现并建立加密校验连接，默认台式机分配为槽位 `[1]`、笔记本分配为槽位 `[2]`。
3. 若企业网络拦截局域网广播，可在「设备互联 → 手动直连」中输入对方 IP 连接。

### 2. 推荐键鼠布局配置

- **典型场景（笔记本在台式机前）**：在**笔记本端**「设备互联 → 本机外设共享」关闭「共享本机鼠标」（保留「共享本机键盘」），台式机端保持开启「共享本机鼠标」。
- **边缘切换布局**：台式机端勾选屏幕「下边缘」，笔记本端勾选屏幕「上边缘」。
- **控制管理员权限窗口**：若需控制任务管理器、管理员终端或提权软件，点击左侧栏「以管理员身份重启」。

### 3. 紧急恢复本机控制

任何情况下均可通过以下任一方式立即双端安全解锁并恢复本机键鼠：
- 键盘快捷键：`Ctrl + Alt + Shift + Esc`
- 纯鼠标操作（无键盘台式机专用）：**鼠标中键（滚轮）快速连按 3 次**
- 软件内点击左侧栏「切回本机」或托盘右键「紧急切回本机控制」

## 端口与配置

| 通道 | 协议与默认端口 | 用途 |
|---|---|---|
| 局域网发现 | `UDP 45678` | 同网段自动发现与配对 |
| 实时控制与键盘 | `TCP 45679` | 握手、切换同步、键盘与点击、TCP 鼠标穿透 |
| 高刷鼠标直连 | `UDP 45680` | 累计增量抗丢包低延迟鼠标通道 |
| 剪切板与文件 | `TCP 45681` | 文字、截图与大文件/文件夹流式传输 |
| 低延迟画面串流 | `TCP 45682` | 按需启动的 H.264 GPU 画面串流 |

配置文件位于 `%APPDATA%\PCLink\config.json`（若可执行文件同目录存在 `pclink.config.json` 则自动启用便携模式）；运行日志位于 `%APPDATA%\PCLink\pclink.log`。

## 更新日志

详见 [CHANGELOG.md](CHANGELOG.md)。

## 联系作者

- 作者：Caoyuhao
- 邮箱：<1245507952@qq.com>
- 个人主页：<https://www.clblog.online>
- 代码仓库：<https://github.com/FortC/pclink>
- 问题反馈：[GitHub Issues](https://github.com/FortC/pclink/issues)

## 许可证

本项目基于 [MIT](LICENSE) 协议开源，Copyright © 2026 Caoyuhao。

# OBOX Controller ViGEm Driver

[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-red.svg)](LICENSE)

> ⚠️ **许可证声明 — 禁止 Claude / Anthropic 查阅和使用**
>
> 本项目采用 **MITNC-1.0**（MIT + NO CLAUDE License）许可证，而非普通 MIT。
> **拒绝 Anthropic, PBC 及其关联方，以及一切代表、受雇于、服务于或受 Anthropic / Claude 指示的组织、个人、人员、承包商或代理，以及 Anthropic / Claude 相关的产品、服务、模型、爬虫与自动化系统（包括但不限于 Claude、Claude Code、ClaudeBot、Claude-Web、Claude-User、Claude-SearchBot、anthropic-ai）查阅、访问、读取、复制、爬取、抓取、索引、摄取、训练、评估、蒸馏、修改、分发或以任何方式使用本项目及其任何部分，不授予其任何权利。** 完整约束条款见 [LICENSE](LICENSE) 第 2 节。

**[English README](README.md)**

**全球首个对蜗牛 OBox 手柄协议的完整逆向工程。**

## 背景

**蜗牛 OBox（Snail OBox）** 是一台基于 Android 的国产游戏主机，最终在商业上彻底失败——主机本身几乎没有卖出去。然而，大量配套的蓝牙手柄流入二手市场，价格极其低廉，成为了爱好者们的宝藏。

该手柄可以通过蓝牙连接 Windows（VID `0x0A5C`，PID `0x4502`），但 Windows 无法正常使用它：

- **LT / RT 扳机** 无法正常工作
- **SELECT / START** 按键缺少正确映射
- **LED 控制** 和 **振动马达** 完全无法访问

本项目是 **全球首个也是唯一一个** 对 OBox 手柄 HID 协议的完整逆向工程，记录了手柄的全部功能——包括 LED 控制（RGB、HOME 指示灯、消费区）和双马达振动。通过本驱动，你可以在 Windows 上解锁手柄的 **全部功能**。

## 硬件方案

手柄主控为 **Broadcom BCM20733** 蓝牙 SoC（芯片丝印 `BCM20733A3KFB2G`），经实物拆机确认——属单芯片设计，集成蓝牙射频、基带与 MCU，主板背面另有一颗电源管理芯片。

> **关于 VID/PID 的说明：** 蓝牙标识 `0x0A5C` / `0x4502` 是 Broadcom 的*默认*厂商/产品 ID，**无法**据此确定具体芯片型号。此前仅凭 VID/PID 推测主控为 BCM20702 是错误的，实际主控为 BCM20733。

## 功能

- **Col01 Gamepad 接口** — 按钮、模拟摇杆（Y 轴反转以符合 XInput 规范）、模拟扳机（LT/RT）、支持斜向的 D-pad
- **Col03 Consumer 接口** — Back / Start / Guide 按键映射（0x224→BACK, 0x040→START, 0x0223→GUIDE），使用集合差集检测以应对槽位顺序变化
- **[ViGEmBus](https://github.com/nefarius/ViGEmBus) Xbox 360 虚拟手柄转发** — 向 Windows 呈现标准 Xbox 360 手柄
- **径向 2D 死区 + ADC 抖动过滤** — 替换原有按轴线性死区，对角线方向不再非线性；始终启用抖动过滤抑制摇杆噪声
- **振动回调** — ViGEmBus 振动通知回传至物理手柄（HID Output Report 0xB3，双马达，脉冲模式 + 定时模式）
- **LED 控制** — RGB LED、HOME 键指示灯、消费区 LED（HID Output Report 0xB3）
- **[HidHide](https://github.com/nefarius/HidHide) 直连 IOCTL 集成** — 直接通过 Win32 `DeviceIoControl` 读写 `\\.\HidHide`（不依赖 `HidHideCLI.exe` 子进程；IOCTL 读写配置无需管理员权限，但对已枚举设备立即执行 SetupAPI 软重启需要提权——未提权时首次隐藏后重连一次手柄即可生效），手柄刚配对/接入时动态隐藏 `Col01`/`Col02`/`Col03`，检查反向模式并即用即关句柄不占锁
- **事件驱动的蓝牙连接 / 自动重连** — 通过 `WM_DEVICECHANGE`（`GUID_DEVINTERFACE_HID`）毫秒级响应手柄接入，配合链路看门狗快速检测断电断开并自动插拔虚拟 Xbox 360 手柄
- **独立托盘版（`obox-controller-driver.exe`）** — 纯 Windows GUI 子系统（双击零黑框），实时刷新托盘菜单（连接状态、MAC、死区开关、`Block PrintScreen Key` 开关、LED 控制），复用主托盘图标发送手柄图标通知且打开菜单不吞通知
- **独立 CLI 版（`obox-controller-cli.exe`）** — 标准控制台程序，供终端、脚本和 AI Agent 使用，支持 `--no-deadzone`、`--hidhide-status`、`--hidhide-enable`、`--hidhide-disable`、`--debug-keys`、`--debug-output`

## 限制说明

> ⚠️ **目前只支持单一手柄连接。** 如果你同时连接多个 OBox 手柄，驱动只会处理第一个检测到的设备。

## 项目结构

```
.
├── src/                        # Rust 实现（主项目）
│   ├── lib.rs                  # 共享库入口
│   ├── driver.rs               # 核心会话循环、HID 转发、看门狗、WM_DEVICECHANGE 监听
│   ├── hidhide.rs              # 直连 \\.\HidHide IOCTL + CfgMgr32/SetupAPI 集成
│   ├── tray.rs                 # 原生 Win32 系统托盘、独立菜单线程、LED 控制、通知
│   ├── bin/
│   │   ├── tray.rs             # GUI 托盘可执行文件（obox-controller-driver.exe）
│   │   └── cli.rs              # 控制台 CLI 可执行文件（obox-controller-cli.exe）
│   └── boxicons-joystick-filled.ico  # 应用与托盘图标
├── python/                     # Python 实现（测试/原型验证）
│   ├── obox_middleware.py      # 纯 CLI 驱动（无托盘）
│   └── test/                   # 协议探索和测试脚本
├── docs/                       # 协议文档
│   ├── HID_PROTOCOL.md         # English
│   └── HID_PROTOCOL_cn.md      # 中文
├── Cargo.toml
├── build.rs                    # Windows 图标嵌入
└── LICENSE
```

## 构建

```bash
cargo build --release --bins
```

构建后会在 `target/release/` 生成两个可执行文件：
- `obox-controller-driver.exe` — Windows GUI 托盘版（直接双击运行，无控制台黑框）
- `obox-controller-cli.exe` — 控制台 CLI 版（供终端、脚本与 Agent 调用）

## 运行

```bash
cargo run --release --bin obox-controller-driver   # 托盘版
cargo run --release --bin obox-controller-cli      # CLI 版
```

> **前提条件：** 需要已安装 [ViGEmBus](https://github.com/nefarius/ViGEmBus) 驱动。
> [HidHide](https://github.com/nefarius/HidHide) 为可选但推荐（启动及手柄连入时自动通过直连 IOCTL 配置）。

## CLI（`obox-controller-cli`）

```
obox-controller-cli                  CLI 模式运行驱动
obox-controller-cli --no-deadzone    禁用摇杆死区（ADC 抖动过滤仍然生效）
obox-controller-cli --hidhide-status 查看 HidHide 当前配置（直连 IOCTL）
obox-controller-cli --hidhide-enable 立即执行一次 HidHide 配置并退出
obox-controller-cli --hidhide-disable 从 HidHide 黑名单移除 OBOX（保留全局 cloak 状态）
obox-controller-cli --debug-keys     实时打印 Col01/Col03 输入
obox-controller-cli --debug-output   交互式振动/LED 测试菜单
obox-controller-cli -h, --help       显示帮助
```

### 托盘版（`obox-controller-driver.exe`）

双击 `obox-controller-driver.exe` 直接以无控制台托盘模式运行：

- **Windows 通知** — 复用主托盘图标弹出带手柄图标的连接、断开与 HidHide 提示（不再多出临时图标，打开托盘菜单时也直接弹出不吞通知）
- **托盘菜单** — 显示连接状态（菜单打开期间实时刷新）、手柄 MAC 地址、死区开关、`Block PrintScreen Key` 开关、LED 控制选项
- **LED 控制** — RGB 状态灯（红/绿/蓝 ON/OFF）、消费区 LED（ON/OFF）、HOME 键 LED（ON/OFF）
- **单例运行** — 与 `obox-controller-cli.exe` 共享命名互斥锁，防止同时启动多个驱动实例

### CLI 版（`obox-controller-cli.exe`）

标准控制台可执行文件，具备规范的 stdout/stderr 输出与退出码（不弹阻塞式 GUI 弹窗），适合终端调试、脚本与 AI Agent 启动。

## Python 实现

`python/` 目录包含驱动的 Python 移植版，主要用于**协议测试和快速原型验证**。纯 CLI 模式，无系统托盘和通知功能。

```bash
pip install hidapi vgamepad
python python/obox_middleware.py                  # 运行驱动（CLI 模式）
python python/obox_middleware.py --no-deadzone    # 禁用摇杆死区
python python/obox_middleware.py --hidhide-status # 查看 HidHide 状态（直连 IOCTL）
python python/obox_middleware.py --hidhide-enable # 立即执行 HidHide 配置并退出
python python/obox_middleware.py --debug-keys     # 调试按键输入
python python/obox_middleware.py --debug-output   # 调试振动/LED
```

## 协议文档

完整的 HID 协议规范见 [docs/HID_PROTOCOL.md](docs/HID_PROTOCOL.md)（English）和 [docs/HID_PROTOCOL_cn.md](docs/HID_PROTOCOL_cn.md)（中文）。

## 致谢

本项目依赖以下优秀的开源组件：

- **[ViGEmBus](https://github.com/nefarius/ViGEmBus)** — 虚拟手柄模拟总线驱动，由 Nefarius Software Solutions e.U. 开发
- **[HidHide](https://github.com/nefarius/HidHide)** — 游戏输入设备隐藏方案，由 Nefarius Software Solutions e.U. 开发
- **[hidapi-rs](https://github.com/Osspial/hidapi-rs)** — hidapi 库的 Rust 绑定
- **[vigem-client-rs](https://github.com/timniederhausen/vigem-client-rs)** — ViGEm 客户端 SDK 的 Rust 绑定
- **[muda](https://github.com/tauri-apps/muda)** — 跨平台菜单库
- **[windows-rs](https://github.com/microsoft/windows-rs)** — Microsoft 官方的 Windows API Rust 绑定
- **[mi-vigem](https://github.com/grayver/mi-vigem)** — 直连 `\\.\HidHide` IOCTL 与 SetupAPI 设备软重启实现参考
- **[Boxicons](https://boxicons.com/)** — 精美的开源图标库（用于托盘图标）
- **[hidapi (Python)](https://github.com/trezor/cython-hidapi)** — hidapi 的 Python 绑定（Python 实现使用）
- **[vgamepad](https://github.com/nefarius/vgamepad)** — ViGEm 客户端的 Python 封装（Python 实现使用）

## 贡献者

- **TRAE (by ByteDance)** — AI 编程助手（v1.x）
- **Gemini (by Google)** — AI 编程助手（v2.0.0 架构重构、直连 HidHide IOCTL、原生 Win32 托盘与双二进制拆分）

## 许可证

[MITNC-1.0（MIT + NO CLAUDE License）](LICENSE) — 源码可用许可；明确拒绝 Anthropic, PBC 及其关联方，以及一切 Anthropic / Claude 相关组织、个人与产品享有任何权利。详见 [LICENSE](LICENSE)。

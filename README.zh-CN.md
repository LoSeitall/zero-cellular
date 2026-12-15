# Zero Cellular

[English](README.md) | **简体中文**

面向 **M5Stack CardputerZero**（QDC507 4G LTE 模块）的独立原生 4G LTE **电话、短信、移动数据与模块调试**应用，按官方 [CardputerZero 应用开发规范](https://cardputer.cc/#/documents/cp0-dev) 设计和打包。

纯 Rust 原生应用：通过 `mmap` 直接渲染 `/dev/fb_lcd`（320×170 RGB565），使用 FreeType 微调的系统字体（`DejaVu Sans` + `Noto Sans CJK SC Medium`），并通过 Linux `evdev` 直接读取 TCA8418C 键盘。

> **本仓库是修复分支。** 主要修复“模块一直离线”的启动路径：daemon 优先建立 IPC、AT 支持 tty + raw USB 回退、USB/ADB 配置回读与回滚。**UI 与键盘交互与上游保持一致**。预编译 `arm64` 安装包见 [v1.0.2-1 Release](https://github.com/LoSeitall/zero-cellular/releases/tag/v1.0.2-1)。

## 手动安装（预编译 `.deb`）

从 [v1.0.2-1 Release](https://github.com/LoSeitall/zero-cellular/releases/tag/v1.0.2-1) 下载 `zero-cellular_1.0.2-1_arm64.deb`，先校验：

```sh
sha256sum zero-cellular_1.0.2-1_arm64.deb
# SHA-256 见 v1.0.2-1 Release notes
```

在 Mac/Linux 主机上通过 ADB 推送安装：

```sh
adb push zero-cellular_1.0.2-1_arm64.deb /tmp/
adb shell "sudo dpkg -i /tmp/zero-cellular_1.0.2-1_arm64.deb"
```

或通过 SSH：

```sh
scp zero-cellular_1.0.2-1_arm64.deb pi@cardputer:/tmp/
ssh pi@cardputer 'sudo dpkg -i /tmp/zero-cellular_1.0.2-1_arm64.deb'
```

安装包的 postinst 会自动：

- 创建 `/var/lib/zero-cellular`（属主 `pi`）；
- `systemctl enable/restart zero-cellular-daemon`；
- `udevadm control --reload-rules` 并触发 tty/usb。

如果是手动解包、没有执行 maintainer scripts，请补跑一次：

```sh
sudo install -d -o pi -g dialout -m 0755 /var/lib/zero-cellular
sudo systemctl daemon-reload
sudo systemctl enable --now zero-cellular-daemon
sudo udevadm control --reload-rules
sudo udevadm trigger --subsystem-match=tty --subsystem-match=usb
```

说明：

- 依赖：`libc6`、`fonts-dejavu-core`。语音通话额外需要 Debian 的 `adb` 包（`sudo apt install adb`）；短信、AT 诊断、移动数据不依赖它。
- 出厂 `2ca3:4006` 模块同样支持：打开 `Dbg → 3.Setup`，按步骤执行初始化。**正常启动不会写 USB/ADB 配置**。
- 卸载：`sudo dpkg -r zero-cellular`。短信数据库、日志、备份仍保留在 `/var/lib/zero-cellular`；需要彻底清理时手动 `sudo rm -rf /var/lib/zero-cellular`。

## CardDock / mobile 模式下的短信（走 DJOneHub agent）

部分 QDC507 模块会保持在 DJOneHub 的 **mobile（iPhone / iPad）** USB 配置
（`diag,ecm,ffs,usb_mbim`）。这个配置没有 USB serial AT 接口，所以基于 AT 的
路径无法启动；但模块上的 DJOneHub agent 仍在运行，并通过 HTTP 提供短信/状态。

AT 不可用时，`zero-cellular-daemon` 会自动改用 agent：

- 在 CardputerZero 上执行 `adb forward tcp:17575 tcp:7575`；
- 短信页（`sms.list`、`sms.send`、`sms.delete_address`、实时接收）走
  `/api/sms` 与 `/api/sms/ack`；
- 顶栏的运营商/频段/信号来自 `/api/status`。

要求：

- CardputerZero 上安装 Debian 的 `adb` 包（`sudo apt install adb`）；
- 模块处于 mobile 模式且 ADB 接口在线（本包的 udev 规则已给守护进程权限）；
- 不需要、也不要启用 ECM 网卡服务。

诊断（只读）：

```sh
/usr/bin/zero-cellular-daemon --agent-probe
```

它会打印 agent health、模块状态和短信数量。**通话/VoLTE 音频仍然需要手机
target 配置（`2c7c:0125` + UAC）；短信、会话和信号在 mobile 模式下无需改模块
即可使用。**

## 功能

- **VoLTE 语音通话（`Phone`）**：拨号盘、最近通话、来电振铃与提醒、实时 `MM:SS` 计时、DTMF、软件即时静音、扬声器音量与麦克风增益；由 `zero-cellular-daemon` 的 16-tap Blackman-sinc `RateBridge`、USB 1ms 零包丢包补偿（PLC）和 PipeWire 音频路由驱动。
- **短信（`SMS`）**：会话列表与未读标记、自动换行聊天气泡（完整拉丁 + CJK 支持）、内联回复，以及 GSM-7 / UCS-2 长短信编辑与字符/分段计数。
- **LTE 状态与设置（`Set`）**：顶栏实时显示运营商、LTE 频段、RSRP 信号格、电量与时间；通过 NetworkManager 干净地开关 `usb0` 移动数据而不打断 VoLTE/SMS；配置扬声器音量、麦克风增益、daemon 状态与自动启停。
- **模块调试与出厂配置（`Dbg`）**：
  - `1.Status`：7 项就绪检查（USB ID `2c7c:0125`、`/dev/cell-at` 与 SIM、VoLTE/IMS、ECM `usb0`、Root ADB、UAC `Baiwang`、Voice PCM `00-04`）。
  - `2.AT Cmd`：交互式 AT 命令控制台，内置常用预设。
  - `3.Setup`：面向全新出厂 `2ca3:4006` QDC507-GL 模块的一键/分步设置（IMS/VoLTE 激活、`QADBKEY` Root ADB 解锁、`2c7c:0125` + ECM + UAC 配置、`/tmp` 语音驱动注入）。
- **CardputerZero 规范兼容**：
  - 无特权 UI 二进制（`/usr/bin/zero-cellular`，以 `pi` 运行，从不使用 root）
  - 后台 systemd 服务（`zero-cellular-daemon.service`，`User=pi`），通过 `permissions.background_service: true` 声明
  - 用户配置存于 `$HOME/.config/zero-cellular/config.json`
  - 全幅 256×256 方形 PNG 图标 + 320×170 PNG 商店截图
  - 键盘操作：非文本模式下 `F/Z/X/C` 方向导航，短按 `Esc` 返回 / 长按 `Esc` 退出到 APPLaunch，`Fn+H`（或 `?`）帮助，`Fn+U/I` 亮度，`Fn+S/D/A` 音量/静音。

## 键盘快捷键

| 按键 | 动作 |
|---|---|
| `Tab` | 切换页签：`Phone` → `SMS` → `Set` → `Dbg` |
| `F / X / Z / C`（或 `Fn + F/X/Z/C`） | 导航模式下 上 / 下 / 左 / 右 |
| `0–9`、`+`、`*`、`#` | 拨号（Phone）或发送 DTMF（通话中） |
| `Enter` | 拨号 / 接听 / 打开会话 / 发送 / 切换设置 |
| `Esc`（短按） | 返回 / 清空 / 拒接或挂断 |
| `Esc`（长按 0.85s） | 退出回 APPLaunch |
| `N`（SMS 页） | 新建短信 |
| `D` / `Del` | 删除选中的最近通话或短信会话 |
| `M` / `Space`（通话中） | 切换麦克风静音 |
| `Fn + H` 或 `?` | 显示/隐藏应用内快捷键帮助 |
| `Fn + D / S / A` | 扬声器音量 + / - / 静音 |
| `Fn + U / I` | 屏幕亮度 - / + |

## 构建与打包

```bash
# 运行单元测试
cargo test

# 为 CardputerZero 交叉编译（arm64）
cargo build --release --target aarch64-unknown-linux-gnu

# 打包 zero-cellular_1.0.2-1_arm64.deb。
# 有 dpkg-deb 时直接使用；没有时 packaging/make-deb.py 会在 macOS 上
# 生成相同的 ar/tar 结构。
./packaging/build-deb.sh
```

## 排查：UI 一直显示模块离线

daemon 现在会**立即建立 IPC socket**，即使 QDC507 仍在枚举；因此 UI 会显示真实模块状态，而不是永久的 “Daemon offline”。连接时优先使用与 AT USB 接口对应的内核 tty，失败后回退到 DJOneHub 现场验证过的 raw USB bulk 接口。

在设备上运行只读诊断（先停服务，避免占用 USB 接口）：

```sh
sudo systemctl stop zero-cellular-daemon
/usr/bin/zero-cellular-daemon --probe
```

报告会列出 USB 设备、当前配置、所有接口/端点、选中的 AT 接口、tty 映射，以及 `ATI` / `USBCFG?` / `usbnet?` / `QADBKEY?` 的原始响应。**该命令不写任何模块配置。** 然后检查：

```sh
journalctl -u zero-cellular-daemon -b --no-pager
sudo udevadm control --reload-rules
sudo udevadm trigger --subsystem-match=tty --subsystem-match=usb
```

daemon 还会把日志追加到 `/var/lib/zero-cellular/daemon.log`（不可写时回退 `/tmp/zero-cellular-daemon.log`），因为 UI 拉起的 daemon 的 stderr 会被丢弃。

语音通话注入额外需要 Debian 的 `adb` 包（`sudo apt install adb`）。短信、AT 诊断和移动数据不需要它；没有 `adb` 时仍可拨号，但模块侧没有音频路由。

正常启动不会写 USB/ADB 配置。只有 `Dbg → Setup` 会修改模块 USB profile，并且现在会先备份原配置、回读校验 `usbnet`，失败自动回滚。

## 许可证

- 应用与 daemon（`zero-cellular`、`zero-cellular-daemon`）：**MPL-2.0**（见 [LICENSE](LICENSE)）
- 捆绑的 QDC507 语音内核模块（`assets/voice-runtime/`）：**GPL-2.0**（见 [COPYING-GPL-2.0](assets/voice-runtime/COPYING-GPL-2.0)）
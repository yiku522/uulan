# Linux 被控端（uulan host）

把一台 Linux 桌面机器做成 uulan 的被控端，让 Windows / macOS 的 uulan 连过来看屏幕、用键鼠、
传文件、听声音。协议与 Windows 被控端完全一致（TCP 47800 控制、UDP 47801 媒体、
UDP 47802 发现），所以现有的客户端不需要任何改动。

```
# 在被控那台 Linux 上
./uulan --host --password 你的密码
```

然后从 Windows 的 uulan 主窗口扫描局域网，或在命令行里：

```
uulan 192.168.1.20 --password 你的密码
```

---

## 1. 编译

本仓库交叉编译（在 Windows 上验证 Linux 目标类型正确）只能保证**能编译**；真正跑要在 Linux 上
构建：

```bash
rustup toolchain install nightly          # gpui-pre 依赖 nightly 的 std::mem::DropGuard
cd projects/uulan
cargo +nightly build --release -p uulan
# 产物：target/release/uulan
```

依赖（Ubuntu 22.04 / 24.04，Fedora 39+ 名字相近）：

```bash
sudo apt install build-essential pkg-config \
    libx11-dev libxext-dev libxfixes-dev \
    libwayland-dev libxkbcommon-dev \
    libfontconfig-dev libfreetype-dev \
    ffmpeg                       # 编码器，必需
# 可选，按需：
sudo apt install xclip wl-clipboard pulseaudio-utils xdotool x11-xserver-utils
```

`ffmpeg` 是编码的唯一硬依赖：Linux 侧不绑定 libva/NVENC 的大结构体（ABI 随版本变），
而是把裸帧喂给 `ffmpeg` 子进程，由它选择 VA-API / NVENC / CPU 编码。

---

## 2. 权限

### 2.1 键鼠注入：`/dev/uinput`

`/dev/uinput` 位于显示服务器**之下**，是 X11 和 Wayland 都能用的唯一注入路径。默认只有 root 可写，
所以要么把用户加进 `input` 组，要么加一条 udev 规则（推荐后者，更精确）：

```bash
# /etc/udev/rules.d/60-uulan-uinput.rules
KERNEL=="uinput", SUBSYSTEM=="misc", MODE="0660", GROUP="input", OPTIONS+="static_node=uinput"
```

```bash
sudo udevadm control --reload-rules && sudo udevadm trigger
sudo modprobe uinput                      # 开机自动加载： echo uinput | sudo tee /etc/modules-load.d/uinput.conf
sudo usermod -aG input "$USER"            # 需要重新登录才生效
```

没有权限时会自动退到 `xdotool`（仅 X11，慢，每个事件一个进程）。启动日志里会写明用了哪条路。

### 2.2 截屏

* **X11**：直接用 `XShmGetImage` 读根窗口，不需要任何授权，也不需要 portal。
* **Wayland**：只能走 xdg-desktop-portal 的 ScreenCast，**每次会话**弹一次"共享你的屏幕"确认框，
  这是 Wayland 的强制设计，普通应用无法绕过。当前版本已留出 portal 握手位置但尚未接 PipeWire
  消费端，Wayland 下会明确报错而不是假装在截——**用 X11 会话即可完整使用**。

### 2.3 声音

`parec` 录 `@DEFAULT_MONITOR@`（PulseAudio 与 PipeWire 的 pulse 服务都提供）。装了
`pulseaudio-utils` / `pipewire-pulse` 就有。

---

## 3. 自检

```bash
./uulan --host-probe
```

输出示例：

```
[    0.001] session: X11
[    0.004] display 0 "DELL U2720Q" card0-DP-1 3840×2160 at (0,0) main on card0 (vendor 10DE)
[    0.020]     capture ok: XShm 15 ms native 3840×2160
[    0.030] encoder V....D libx264
[    0.031] encoder V....D hevc_nvenc
[    0.032] input backend: /dev/uinput virtual device (X11 and Wayland)
```

每一项都能对上就说明六条链路齐全：显示枚举、截屏、编码、注入。

---

## 4. 可调参数

| 变量 | 默认 | 作用 |
|---|---|---|
| `UULAN_FFMPEG` | `ffmpeg` | ffmpeg 的路径 |
| `UULAN_ENC` | `libx264` / `libx265` | 指定编码器，例如 `hevc_nvenc`、`h264_vaapi` |
| `UULAN_PRESET` | `ultrafast` | x264/x265 速度档 |
| `UULAN_GOP` | `120` | 关键帧间隔 |
| `UULAN_VAAPI` | `/dev/dri/renderD128` | VA-API 渲染节点 |
| `UULAN_PAREC` | `parec` | 录音工具路径 |

有独显时 `UULAN_ENC=hevc_nvenc` 能把 CPU 占用降下来；AMD/Intel 用
`UULAN_ENC=h264_vaapi`（需要 `libva` 与对应驱动）。

---

## 5. 与 Windows 被控端的差异

| 能力 | Windows | Linux |
|---|---|---|
| 截屏 | Desktop Duplication | X11: XShm；Wayland: portal（未接 PipeWire） |
| 编码 | 硬件 MFT / NVENC | ffmpeg 子进程（VA-API / NVENC / CPU） |
| 4:4:4 色度 | 支持 | 不支持（固定 4:2:0） |
| 键鼠 | SendInput | `/dev/uinput`，退路 xdotool |
| 光标形状 | 读取位图并下发 | X11: XFixes；Wayland: 由客户端自己画 |
| 剪贴板 | 原生 | `xclip` / `wl-clipboard`，250 ms 轮询 |
| 文件剪贴板虚拟化 | OLE IDataObject | 无（路径本来就在本机，走文件通道） |
| 声音 | WASAPI loopback | `parec` monitor |
| 锁屏/登录界面 | 系统服务可看 | 不可（显示管理器自己的会话） |
| 隐私屏 | 排除出截屏 | X11 覆盖窗口；Wayland 拒绝并回报"不支持" |

**文件传输、剪贴板文字、音频、键鼠、多显示器选择、码率自适应、NACK 重传**这些都不依赖平台，
因为 `host/session.rs`、`host/udp.rs`、`host/adapt.rs` 是和 Windows 共用的同一份代码。

---

## 6. 开机自启（systemd 用户服务）

```ini
# ~/.config/systemd/user/uulan-host.service
[Unit]
Description=uulan host
After=graphical-session.target

[Service]
ExecStart=%h/bin/uulan --host --password 你的密码
Restart=on-failure
# uinput 需要 input 组；Wayland 会话下 portal 需要 DISPLAY/WAYLAND_DISPLAY 环境
Environment=DISPLAY=:0

[Install]
WantedBy=default.target
```

```bash
systemctl --user daemon-reload
systemctl --user enable --now uulan-host
journalctl --user -u uulan-host -f
```

请把密码换成自己的，并注意这个文件是明文——用 `chmod 600` 或用桌面环境的密钥环。

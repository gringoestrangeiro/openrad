# OpenRad

[English](README.md) · [简体中文](README.zh-CN.md)

OpenRad 是 Radmin VPN 的开源 Rust 重实现。它在一个 monorepo 中提供虚拟以太网接口、原生桌面客户端、无头 CLI，以及兼容客户端和自托管协调服务器。

OpenRad 是一个非官方的社区项目，与 Radmin 或 Famatech 无关。Linux 稳定，Windows x64 为实验性支持（已在 Windows 10 上测试），macOS 尚未实现。

**当前版本：[2.5.0](docs/releases/2.5.0.md)** · [更新日志](CHANGELOG.md)

## 组件

| 组件 | 路径 | 状态 |
| --- | --- | --- |
| Rust 桌面端与 CLI | `src/`, `desktop/` | 稳定，规范实现 |
| Android | [`clients/android/`](clients/android/README.md) | 稳定 |
| Python | [`clients/python/`](clients/python/README.md) | 测试版 |
| 自托管服务器（Go） | [`server/`](server/README.md) | 测试版 |
| Paper 插件（Minecraft） | [`clients/plugin/`](clients/plugin/README.md) | 测试版，未包含在 2.5.0 发行包中 |
| Fabric 模组（Minecraft） | [`clients/mod/`](clients/mod/README.md) | 测试版，未包含在 2.5.0 发行包中 |

## 特性

- 桌面端与 CLI 共享同一个 VPN 引擎，每个用户仅维持一个常驻会话。
- 桌面端、CLI（`openrad chat`）和 Python 客户端支持网络聊天与私有 1:1 聊天。
- 公开网络与受密码保护的私有网络、收藏夹、已保存的加入列表，以及按节奏分批加入。
- 直连 TCP、可靠 UDP 和中继三种节点传输方式；支持仅中继模式。
- 节点 RTT 测试、传出广播的包含/排除，以及隐蔽屏蔽。
- Linux TAP 与 Windows TAP-Windows6 虚拟以太网接口。
- 英语、葡萄牙语、俄语和越南语界面。
- 由操作系统托管的凭据存储，以及经过隐私过滤的诊断信息包。

协议与传输的详细信息见[架构指南](docs/architecture.md)。

## 下载

从 [GitHub Releases 页面](https://github.com/gringoestrangeiro/openrad/releases)获取安装包与 SHA-256 校验和。当前版本为 [2.5.0](docs/releases/2.5.0.md)。

- **Linux：** 解压 `openrad-v2.5.0-linux-x86_64.tar.gz`，保持 `openrad` 与 `openrad-desktop` 在同一目录，然后按 [Linux 指南](docs/linux.md)操作。
- **Windows：** 运行发行包中的 `OpenRad-Setup-2.5.0.exe`；安装、诊断与实验性支持的限制请见 [Windows 指南](docs/windows.md)。
- **Android：** 安装 `openrad-2.5.0-android.apk`（需要 Android 8.0 或更高版本）。2.5.0 使用新的签名证书，需要先卸载旧版再全新安装；请先备份数据。详见[发行说明](docs/releases/2.5.0.md)与 [Android 指南](clients/android/README.md)。
- **自托管服务器：** 解压 `openrad-server-v2.5.0-linux-x86_64.tar.gz`（或实验性的 Windows ZIP），运行 `openrad-server serve`；详见[服务器指南](server/README.md)。

## 快速开始

在 Linux 上，以普通用户身份运行桌面客户端：

```sh
./openrad-desktop
```

TAP 辅助程序会通过 Polkit 请求授权（在终端中使用 CLI 时则为 `sudo`）。关闭桌面客户端后，共享的 VPN 服务仍会继续运行；要停止它，请点击 **断开连接** 或运行 `./openrad stop`。

无头 CLI：

```sh
./openrad init --node-name my-device
./openrad start
./openrad status
./openrad ping PEER_RID
./openrad chat list
./openrad chat send --network "My network" hello
```

为任一前端加上 `--data-dir PATH` 可使用独立的配置目录。网络、私有网络密码、聊天、广播目标与设置的说明见 [CLI 指南](docs/cli.md)和[桌面端指南](docs/desktop.md)。

## 文档

| 指南 | 内容 |
| --- | --- |
| [Linux 安装](docs/linux.md) | 依赖、权限、TAP 配置与故障排查 |
| [Windows 安装](docs/windows.md) | 安装程序、TAP 驱动与实验性限制 |
| [桌面端使用](docs/desktop.md) | 桌面操作、聊天、配置与诊断 |
| [CLI 使用](docs/cli.md) | 命令、服务、配置与网络管理 |
| [CLI（葡萄牙语）](docs/cli-pt-BR.md) | CLI、服务与聊天指南 |
| [自托管服务器](server/README.md) | 运行与管理 Go 服务器 |
| [架构](docs/architecture.md) | 组件、协议与传输 |
| [2.5.0 发行说明](docs/releases/2.5.0.md) | 变更、发行包、验证与限制 |

## 从源码构建

需要 Rust 1.95 或更高版本。在 Debian 或 Ubuntu 上：

```sh
sudo apt install build-essential pkg-config libx11-dev libxkbcommon-dev \
  libwayland-dev libgl1-mesa-dev iproute2 sudo pkexec gnome-keyring curl
cargo build --workspace --release --locked
```

格式化、测试与 lint：

```sh
cargo fmt --all -- --check
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
```

Go 服务器使用 `server/go.mod` 指定的工具链构建；详见[服务器指南](server/README.md)。需要特权的 Linux TAP 测试为可选项；见 [docs/linux.md](docs/linux.md#optional-interface-test)。

## 安全与数据

桌面端凭据保存在操作系统的凭据存储中；CLI 将身份与状态保存在私有配置目录中。身份文件应视为凭据，切勿提交或分享。诊断信息可能包含节点 ID、地址和网络名称，但不包含密码、密钥或数据包内容。报告与维护策略见 [SECURITY.md](SECURITY.md)。

## 致谢与许可

密码学工作由 asimplestray 贡献；完整贡献者名单见 [CREDITS.md](CREDITS.md)。OpenRad 基于 [MIT 许可证](LICENSE)分发。

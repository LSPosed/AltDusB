# AltDusB

[English](README.md) | [简体中文](README.zh-CN.md)

AltDusB 是面向 KernelSU 的独立 ADB daemon，支持 **USB 救援**、局域网 TCP、客体到宿主的 `vsock` 以及 Unix 域套接字。TCP、vsock 和 Unix 连接均使用 TLS 1.3。

使用标准 `adb` 客户端连接，并在 KernelSU WebUI 中管理配对、端口、网络接口与权限。系统 `adbd` 及其现有密钥保持不变。

AltDusB 基于 [altdb](https://github.com/Dr-TSNG/altdb)。模块作者为 **Nullptr** 和 **yujincheng08**。KernelSU 以独立的模块 ID `altdusb` 安装 AltDusB。切换前请先停用原模块，并单独为这个安装配对。`/data/adb/altdb` 中的设置和密钥仍属于原模块。

## 功能亮点

- **USB 救援**：已配对的电脑可在开机过程中，或每当有兼容的 USB 连接可用时，获得离线 shell 和文件访问能力。[配置 USB](#usb-救援)。
- **socket 传输的 TLS 1.3**：TCP 连接使用 6 位 SPAKE2 配对码和按主机授权，不提供明文回退。`vsock` 和 `unix` 直接在 TLS 中验证已确认的宿主对端，无需配对。
- **权限隔离**：网络解析运行在降权的 `altdusb_net` 工作进程中（UID 2000，通过 KernelSU 禁止提权），每个 ADB 服务则运行在独立隔离的子进程中。
- **日常 ADB 支持**：交互式与非交互式 shell、`push`/`pull` 文件同步、应用安装/卸载、`logcat`、`reboot` 以及 `forward`/`reverse` 端口转发。
- **灵活网络**：默认自动绑定活跃的 Wi-Fi IPv4 接口并启用 mDNS 发现，也可绑定指定接口（以太网、VPN、蜂窝网络等），并应用逐接口 socket 绑定与入口过滤。`vsock` 与 `unix` 不依赖网络接口和 IP 地址。
- **干净的生命周期**：在 `post-fs-data` 阶段提前启动，系统调试开启时自动让位，支持 KernelSU 热安装，并在仅框架软重启期间保留活动会话。
- **内置 WebUI**：实时状态、一键复制命令、配对码显示、设置、主机管理和诊断日志，支持英语与简体中文。
- **WebUI HTTP 端口**：在所选局域网接口与回环地址上提供受密码保护的 WebUI HTTP 端口，可直接用浏览器或 `adb forward` 访问，无需通过 KernelSU Manager。

## 运行要求

- **Android 11+**（API 30+），**ARM64**（`arm64-v8a`）
- **KernelSU v3.2.5**（`32525`）或更高版本
- 电脑需安装标准 **`adb`**：
  - **USB**：需要数据线、兼容的 USB gadget 配置，并且电脑已通过 TCP 配对
  - **TCP**：可访问的 IPv4 网络
  - **vsock**：提供 `AF_VSOCK` 传输的虚拟机环境
  - **Unix**：本机或容器宿主可访问 `/data/adb/altdusb/transport.sock`

## 快速开始（TCP）

1. 在 KernelSU Manager 中安装模块 ZIP。支持热安装的 KernelSU 版本会立即启动；否则按提示重启。
2. 关闭系统 **USB 调试** 和 **无线调试**。
3. 打开模块 **WebUI**，点击 **开始配对**。
4. 在电脑上执行 WebUI 显示的命令，并输入 6 位配对码：

   ```sh
   adb pair <PHONE_IP>:<PAIRING_PORT>
   adb connect <PHONE_IP>:<CONNECTION_PORT>
   ```

> 配对与连接使用不同端口。配对窗口保持 5 分钟，单次成功配对后自动关闭。之后可直接用 `adb connect` 重连，或让 `adb` 通过 mDNS 自动发现设备。

## 控制与共存

- **启用 / 停用**：可通过 WebUI 主开关、KernelSU 模块 **Action** 按钮或 `altdusb ctl toggle` 切换 AltDusB。停用会持久化状态并断开活动会话。
- **与系统调试共存**：系统 USB 调试或无线调试开启（或系统 `adbd` 正在运行）时，TCP、vsock 和 Unix 会自动暂停并关闭监听与会话。关闭系统调试且 `adbd` 停止后，AltDusB 自动以 `shell` 权限恢复。

## 设置

所有选项均在模块 WebUI 中配置：

| 设置 | 默认值 | 说明 |
| --- | --- | --- |
| **传输后端** | `TCP` | 在 `TCP`、`vsock`、`Unix` 之间选择。切换会断开会话并关闭配对；非 TCP 模式下 TCP 设置会被保留。 |
| **USB** | `关闭` | `仅开机` 在 Android 完成开机前提供救援访问；`永久` 还会在开机后持续监听 USB 连接。系统 adbd 始终优先。 |
| **连接端口** *（TCP）* | `随机` | 使用随机端口或固定端口（`1024–65535`）。端口冲突会报告错误。`vsock` 固定监听 `5555`。 |
| **mDNS 发现** *（TCP）* | `开启` | 在已绑定的局域网接口（`Wi-Fi` / 以太网）上广播连接与配对服务。不支持组播的接口会被跳过，不影响启动。 |
| **网络接口** *（TCP）* | `自动（Wi-Fi）` | 未选择接口时自动绑定活跃的 Wi-Fi IPv4 接口；也可仅绑定选中的接口（以太网、VPN、蜂窝网络等），并应用逐接口 socket 绑定与入口过滤。 |
| **要求宿主 PID 命名空间** *（Unix）* | `关闭` | 连接始终要求 `SO_PEERCRED` 的 `uid == 0`。开启后还要求 `pid == 0`（容器 PID 命名空间外的 root 对端）。 |
| **对端 SELinux 上下文** *（Unix）* | *（空）* | 可选。设置后通过 `SO_PEERSEC` 精确校验对端的 SELinux 上下文。 |
| **允许 adb root** | `关闭` | 允许 `adb root` / `adb unroot` 在保持 TLS 连接和已有服务不变的情况下，切换 *新* 服务的权限。切换该设置会断开现有会话；服务重启后恢复为 `shell`。 |
| **独立 PTY** | `关闭` | 在新的 `devpts` 实例中分配终端 PTY，同时让 shell 保持原挂载命名空间。需要重新打开终端的程序应使用已有 FD 或 `/dev/tty`，而不是 `tty` 返回的路径。 |
| **WebUI HTTP 端口** | `关闭` | 在受密码保护的端口上提供模块 WebUI，监听所选 IPv4 接口与回环地址（`127.0.0.1`）。端口可随机或固定（`1024–65535`）。HTTP 会明文传输密码，请仅在可信网络中使用。 |
| **已配对电脑** *（TCP 与 USB）* | — | 撤销主机授权会立即断开该主机；重新连接前必须再次配对。 |
| **语言** | `跟随系统` | 跟随系统语言（`English` / `简体中文`），也可在设备上手动指定。 |

### WebUI HTTP 端口

HTTP 端点默认关闭，使用独立于 ADB 配对密钥的密码认证。

1. 打开模块 WebUI，启用 **WebUI HTTP 端口**，设置至少 8 个字符的密码并保存。启用前必须先设置密码。
2. 选择随机端口或固定端口（`1024–65535`），然后在状态面板或 `altdusb ctl status` 的 `webui.endpoints` 中查看访问地址。
3. 在电脑上打开 `http://<手机IP>:<端口>/`，在手机浏览器中打开 `http://127.0.0.1:<端口>/`，或转发端口：

   ```sh
   adb forward tcp:18081 tcp:<WEBUI_PORT>
   # 然后打开 http://127.0.0.1:18081/
   ```

服务会绑定所选的 IPv4 接口（默认自动 Wi-Fi）以及 `127.0.0.1`。WebUI 端口不应用 ADB 传输的网卡绑定和入口过滤，因此手机浏览器和 `adb forward` 均可访问。登录成功后会创建一个有效期 12 小时的内存会话，使用 HttpOnly、`SameSite=Strict` Cookie（API 也接受 `Bearer` 令牌）。同一来源地址连续 5 次密码错误后会被封锁 30 秒。修改密码或 WebUI 设置会重启 HTTP 端点并使浏览器会话失效，但不会重建 ADB/vsock/Unix 传输监听，也不会中断已有 ADB 会话。

未登录时访问 `/` 会跳转到独立的密码登录页 `/login`；控制面板及其资源只对已认证会话提供，控制页内不再包含登录遮罩。登录成功后浏览器返回 `/`，会话失效时会跳回 `/login`。

密码以 PBKDF2-HMAC-SHA256 加盐哈希保存在仅 root 可读的 `/data/adb/altdusb/webui.password`。HTTP 页面没有 TLS，密码会以明文经过网络传输，因此请仅在可信网络中使用。

### 权限、Shell 环境与升级

- 会话默认以 `shell` 权限启动；能否使用 `su` 取决于 KernelSU 对 `shell` 的授权。
- 执行 `adb root` 后，新 shell 会在 `PATH` 末尾追加 `/data/adb/ksu/bin`。交互式 shell 会在 `/data/adb/ksu/.ksurc` 存在时加载它，与 KernelSU 行为一致；非交互式命令（`adb shell <cmd>`、`adb exec-out <cmd>`）不会加载。执行 `adb unroot` 后，新 shell 恢复默认环境。
- 模块更新会保留设置与已配对电脑（热安装会重启 daemon 并断开会话，但不需要重新配对）。卸载会删除 AltDusB 自己的数据目录（`/data/adb/altdusb`）。

## USB 救援

1. 先完成 [TCP 快速开始](#快速开始tcp) 中的配对步骤。
2. 在 WebUI 中打开 **设置 → USB**，选择 **仅开机** 或 **永久** 并保存。USB 与所选的 socket 后端相互独立。
3. 连接 USB 数据线。`仅开机` 需要在重启前连接；`永久` 也可以在开机后连接。
4. 运行 `adb devices -l` 并选择 USB 序列号，然后执行 `adb -s <USB_SERIAL> shell`。也可以使用 `adb -s <USB_SERIAL> push` 和 `pull` 传输文件。

配对密钥可离线使用。USB 使用 ADB AUTH，不做传输层加密，请使用可信的数据线和主机。Shell、PTY、exec 和文件同步以 Android shell 用户身份运行。USB 还支持通过 `adb forward` 转发到 `localabstract:` 套接字（用于 Chrome 与 WebView DevTools）。USB 不支持新配对、`adb root`、其它转发目标和反向转发。

`仅开机` 模式在 `sys.boot_completed` 变为 `1` 时结束。早期访问能力取决于设备暴露 USB 控制器和 gadget 的时间。两种模式下系统 `adbd` 都优先。

USB 需要设备模式的控制器、已有的带配置的 ConfigFS gadget 以及 FunctionFS 支持。控制器会在运行时发现布局，包括单 gadget 和没有 MTP 的配置。它不会创建或删除 gadget。固件支持程度各有不同。添加接口或把控制权交回 Android 时，可能短暂影响其它 USB 功能。枚举后请打开新的 shell。可在 **诊断** 中查看 USB 事件。连接数只统计所选 socket 后端。

## vsock 后端

在 WebUI 中选择 **vsock**（或在配置中设置 `"backend": "vsock"`）。`vsock` 后端完全独立于 Wi-Fi、以太网和 IP 地址。

- 监听 `AF_VSOCK` 端口 `5555`，仅接受来自虚拟机宿主（`CID 2`）的 TLS 1.3 连接。
- 宿主在 TLS 握手期间证明自己持有 ADB 密钥，无需配对步骤或配对记录，因此任何运行该虚拟机的宿主都可以直接用自己的 ADB 密钥连接。
- 可直接配合 SuperAVD 的宿主桥接使用。在 Linux 宿主上，将客体端点转发到回环地址（只绑定 `127.0.0.1`，因为任何能访问该桥接的客户端都拥有宿主 ADB 访问权限）：

```sh
socat TCP4-LISTEN:15555,bind=127.0.0.1,reuseaddr,fork VSOCK-CONNECT:<GUEST_CID>:5555
adb connect 127.0.0.1:15555
```

## Unix 域套接字后端

在 WebUI 中选择 **Unix**（或在配置中设置 `"backend": "unix"`）。该后端监听 AltDusB 私有状态目录中的 `/data/adb/altdusb/transport.sock`（权限 `0600`），不需要额外挂载，也不依赖 Wi-Fi、以太网和 IP 地址。

每个被接受的连接在 TLS 开始前都会经过内核校验：

- `SO_PEERCRED` 始终要求 `uid == 0`。
- 当启用 `"unix_require_ancestor_pidns": true`（默认关闭）时，`SO_PEERCRED` 还要求 `pid == 0`，Linux 仅对容器外祖先 PID 命名空间中的对端返回该值。
- 当设置 `"unix_peer_context"`（例如 `"u:r:host_daemon:s0"`）时，`SO_PEERSEC` 必须与该 SELinux 上下文完全一致。

对端在 TLS 1.3 中证明自己持有 ADB 密钥，不使用 TCP 配对记录。在父命名空间中运行的宿主桥接可通过 `/proc/<container_init_pid>/root/data/adb/altdusb/transport.sock` 连接，并转发一个回环 TCP 端口给 `adb connect`。

## 命令行

二进制安装在 `/data/adb/modules/altdusb/bin/altdusb`（CLI 输出始终为英文）：

```sh
altdusb ctl status       # 显示 daemon 状态、端点、配置与已配对主机（JSON）
altdusb ctl toggle       # 启用或停用 AltDusB
altdusb ctl pair-start   # 开启 5 分钟的 TCP 配对窗口
altdusb ctl pair-stop    # 关闭当前配对窗口
altdusb ctl logs         # 显示最近的 daemon 事件
altdusb doctor           # 检查 KernelSU 版本、UAPI 与禁止提权隔离
```

## 限制与故障排查

- **不支持**：JDWP/IDE 调试、增量安装、`remount`、`verity` 以及 recovery sideload。部分命令仍受设备权限限制。
- **连接问题**：查看 WebUI 中的状态原因和 **诊断** 日志，确认系统 USB/无线调试已关闭；如果服务不可用，运行 `altdusb doctor`，并尝试页面显示的手动 `adb connect` 命令。
- **WebUI 打不开**：确认已在模块设置中设置密码并启用 HTTP 端口，检查状态面板显示的 URL。电脑与手机不在同一网络时，可使用 `adb forward tcp:18081 tcp:<端口>` 后访问 `http://127.0.0.1:18081/`；手机浏览器可直接访问 `http://127.0.0.1:<端口>/`。

## 文档

- [架构与安全边界](docs/ARCHITECTURE.md)
- [构建与开发](docs/BUILD.md)
- [验收记录](docs/VALIDATION.md)

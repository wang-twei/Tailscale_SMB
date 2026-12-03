# Tailscale SMB Opener

通过 Tailscale 快速打开 SMB 共享文件夹，并测试文件上传和下载速度。适用于 Windows 10 和 Windows 11 x64。

**[下载 Windows x64 EXE](https://github.com/wang-twei/Tailscale_SMB/releases/latest/download/tailscale-smb-opener.exe)** · [查看发布记录](https://github.com/wang-twei/Tailscale_SMB/releases)

## 打开共享文件夹

1. 下载 `tailscale-smb-opener.exe` 后双击运行。
2. 登录 Tailscale，确保本机能访问目标主机的 TCP 445 端口。
3. 填写目标主机的 Tailscale IP（例如 `100.64.0.1`）和共享路径（例如 `share` 或 `share\work`）。
4. 需要指定凭据时，展开 **可选认证** 填写用户名和密码。留空时沿用 Windows 当前或已保存的凭据。
5. 点击 **打开共享文件夹**。需要下次回填时，先勾选 **记住当前配置**。已保存的目录可从历史记录切换或删除。

## 测试上传和下载速度

填写目标共享后，点击 **测试上传 / 下载**。默认为 64 MiB，也可以选 8 或 256 MiB。工具先向共享目录上传临时文件，再读回同一个文件，分别以 MiB/s 显示速度。

测速需要目标目录的读取、写入和删除权限。临时文件在测试结束后自动清理。要确认测速时的 Tailscale 路径，可在传输期间运行 `tailscale status`，查看目标一行的 `direct`（直连）、`relay`（DERP 中转）或 `peer-relay`（经 Tailnet 内设备中转）。[Tailscale 连接类型](https://tailscale.com/docs/reference/connection-types)

## 配置文件

历史记录保存在 `%APPDATA%\tailscale-smb-opener\config.json`，文件仅包含配置名、主机 IP 和共享路径。

## 从源码构建

在 Windows 上准备 Rust 1.88 或更高版本的 MSVC 工具链、Visual Studio C++ 构建工具和 Windows SDK。

```powershell
git clone https://github.com/wang-twei/Tailscale_SMB.git
cd Tailscale_SMB
cargo build --release --locked
```

构建产物位于 `target\release\tailscale-smb-opener.exe`。

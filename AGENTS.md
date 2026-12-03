# 版本发布

每次按用户要求交付新版本时，将源码和 Windows x64 单文件 EXE 发布到 [wang-twei/Tailscale_SMB](https://github.com/wang-twei/Tailscale_SMB)。

1. 用 Cargo.toml 和 Cargo.lock 记录新版本。沿用已发布版本的编号规则。
2. 运行 Release 测试和构建，提交并推送与本次发布相关的项目文件。
3. 为版本创建 v 前缀的 Git 标签和 GitHub Release。将 target/release/tailscale-smb-opener.exe 作为 Release 附件上传。
4. 确认 Release 附件可下载，并把 Release 链接交给用户。

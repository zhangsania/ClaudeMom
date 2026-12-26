YClaude 下载工具 0.1.35 · Windows x64

解压后打开 YClaude-Downloads_0.1.35_x64.exe。需要 Windows 和 .NET Framework 4.8。
选择 Desktop 19.39161.7 或 Code 2.1.354，点击“下载文件”，选择一个尚未使用的文件名。
程序从 https://download.yueziyue.uk:8443/yclaude/ 获取所选文件，显示已下载大小、平均速度和进度。
下载工具内置了专用证书指纹，无需在系统中安装证书。如果此端口不可用或证书不匹配，下载将停止，不会改连官方站点。
网络中断会从头重试，最多三次。取消会清理未完成的文件。完整文件通过大小和 SHA-256 校验后才会保存。
如果下载站尚未发布目标文件，下载会失败，不会自动切换到其它版本。

这是独立下载工具。它不会安装或启动 Claude、读取账户、代理请求或修改已有的 Desktop 配置。
macOS Universal 是手动安装的 ZIP 包。Windows Code 文件是 .zst 压缩包，需要解压后再使用。

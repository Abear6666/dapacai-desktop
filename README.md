# 大趴菜桌面客户端（Tauri 2 瘦壳 · Windows / macOS）

直连 `https://canvas.dapacai.com` 的跨平台桌面端壳层，提供：
- 本机视频/图片自动归档与本地 SSD 秒播协议（`dapacai-media`，HTTP 206 Range）
- 剪映 / CapCut 草稿目录自动识别与一键直写
- 画布与素材库批量原文件下载、原生另存为对话框

## 云端构建 macOS 通用版 DMG

前往仓库 **Actions -> Build Desktop macOS (DMG) -> Run workflow**，选择目标架构（默认 `universal-apple-darwin`，同时支持 Apple Silicon M 系列与 Intel Mac）。
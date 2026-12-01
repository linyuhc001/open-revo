# 文件搜索

主页内嵌 WebView2 搜索面板：搜索应用与全盘文件名。输入即过滤，回车打开；伴随服务随面板按需启停。默认端口 19112。

## 目录

- `index.html` — WebView2 tab 前端
- `manifest.json` — 插件清单（id: `file-search`）
- `sidecar/` — Rust 伴随服务源码（Cargo 工程，默认 feature = 文件名版）

## 索引

- `index.json`：开始菜单/桌面等应用入口索引
- `filename.idx`：全盘文件名紧凑索引（前缀压缩）

页面「索引」页可重建；常用目录在唤醒时增量追加，搜索命中的失效路径自动清理。

## 构建

```powershell
cd plugins_sample/webview2/file-search/sidecar
cargo build --release --target x86_64-pc-windows-msvc
```

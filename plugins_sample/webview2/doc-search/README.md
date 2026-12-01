# 文档搜索

主页内嵌 WebView2 搜索面板：搜索应用、全盘文件名与文档正文。输入即过滤，回车打开；伴随服务随面板按需启停。默认端口 19113。

## 目录

- `index.html` — WebView2 tab 前端（含正文索引入口）
- `manifest.json` — 插件清单（id: `doc-search`）
- `sidecar/` — Rust 伴随服务源码（Cargo 工程，`fulltext` feature = 文档版）

## 索引

- `index.json`：开始菜单/桌面等应用入口索引
- `filename.idx`：全盘文件名紧凑索引（前缀压缩）
- `docindex/`：Tantivy 正文索引（不存储正文，命中时回读生成摘要）

支持 txt/md/log/ini/json/csv 及 docx/xlsx/pptx/pdf 正文；中文按单字切分，无需分词库。页面「索引」页可重建正文索引，唤醒时自动增量刷新。

## 构建

```powershell
cd plugins_sample/webview2/doc-search/sidecar
cargo build --release --features fulltext --target x86_64-pc-windows-msvc
```

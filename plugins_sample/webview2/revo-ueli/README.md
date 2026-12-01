# Revo Ueli

主页内嵌 WebView2 搜索面板：搜索应用、文件与（可选）文档正文。输入即过滤，回车打开；伴随服务随面板按需启停。

## 目录

- `index.html` — WebView2 tab 前端
- `manifest.json` — 插件清单，默认注册端口 19112
- `sidecar/` — Rust 伴随服务源码（Cargo 工程）

## 两个版本

同一份源码通过 Cargo feature 编译出两个可执行文件：

| 版本 | feature | 产物 | 说明 |
|---|---|---|---|
| 文件名版 | 默认 | `revo-ueli-service.exe` | 应用索引 + 全盘文件名索引，体积小 |
| 文档版 | `fulltext` | `revo-ueli-service-fulltext.exe` | 额外支持 txt/md/log/Office/PDF 正文检索（Tantivy 单字分词，中文友好） |

CI：`.github/workflows/ueli-sidecar.yml`，push 到 `dev` 或手动触发，上传 `revo-ueli-editions` artifact。

两个版本共用同一套接口（`/api/health`、`/api/search`、`/api/open`、`/api/index/full` 等），文档版额外提供：

- `GET /api/index/docs/status` — 正文索引状态
- `POST /api/index/docs` — 重建正文索引

## 本地构建

```powershell
cd plugins_sample/webview2/revo-ueli/sidecar
cargo build --release --target x86_64-pc-windows-msvc
cargo build --release --features fulltext --target x86_64-pc-windows-msvc
```

## 索引说明

- `index.json`：开始菜单/桌面等应用入口索引
- `filename.idx`：全盘文件名紧凑索引（前缀压缩）
- `docindex/`：文档版 Tantivy 正文索引（不存储正文，仅索引；摘要命中时回读文件）

页面“索引”页可手动重建应用索引与全盘索引；文档版另有正文索引按钮。常用目录在每次唤醒时增量追加，搜索命中的失效路径会自动清理。

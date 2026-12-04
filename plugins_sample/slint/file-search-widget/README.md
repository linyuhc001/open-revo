# 文件搜索挂件（测试版）

用 Slint 原生渲染的文件搜索挂件，复用 `file-search` 的伴随服务，只做快捷键呼出/关闭的验证。

## 安装

把整个插件目录放到 `%APPDATA%\OpenRevo\plugins\file-search-widget\`，其中包含：

```
manifest.json
widget.slint
sidecar/file-search-service.exe
```

在 OpenRevo 设置里启用插件。伴随服务默认端口 `19114`（`file-search` 用 19112、`doc-search` 用 19113），避免测试时互相冲突。

## 测试

1. 按 `Ctrl+Alt+W`，应弹出居中的搜索挂件并聚焦输入框。
2. 输入关键词，宿主会把查询转发给 `http://127.0.0.1:19114/api/search` 并回填结果。
3. 点击结果用宿主进程打开文件；点击右上角 ✕ 或再按一次 `Ctrl+Alt+W` 关闭挂件。

`widget.auto_start=false`，所以开机不会自动弹出；挂件完全由快捷键按需拉起。

## 说明

Slint 解释器没有网络栈，挂件的输入/打开/关闭通过 stdout JSON 行交给宿主，由宿主调用伴随服务 HTTP API。

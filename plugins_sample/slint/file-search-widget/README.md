# 文件搜索挂件（测试版）

用 Slint 原生渲染的文件搜索挂件，复用 `file-search` 的伴随服务，只做快捷键呼出/关闭的验证。

## 安装

把整个插件目录放到 `%APPDATA%\OpenRevo\plugins\file-search-widget\`，其中包含：

```
manifest.json
widget.slint
sidecar/file-search-service.exe
```

在 OpenRevo 设置里启用插件。挂件与 `file-search` **共用同一个伴随服务和索引**，端口同为 `19112`，不会再单独启动一个服务实例。

## 测试

1. 按 `Ctrl+Alt+W`，应弹出居中的搜索挂件并聚焦输入框。
2. 输入关键词，宿主会把查询转发给 `http://127.0.0.1:19112/api/search` 并回填结果；输入有 160ms 防抖，不会每敲一个键就请求一次。
3. 按住标题栏可拖动窗口；搜索框右侧的 ✕ 可清空输入。
4. 点击结果用宿主进程打开文件；点击右上角 ✕ 或再按一次 `Ctrl+Alt+W` 关闭挂件。

`widget.auto_start=false`，所以开机不会自动弹出；挂件完全由快捷键按需拉起。

## 说明

Slint 解释器没有网络栈，挂件的输入/打开/关闭/拖动通过 stdout JSON 行交给宿主，由宿主调用伴随服务 HTTP API 与 Win32 窗口消息。

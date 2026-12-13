# Chromora 本地调色接口

`photo_control` 是 Chromora 的正式命令行二进制，通过 JSON 请求调用同一套修图引擎。Agent 需要能运行本机命令、读取用户指定的照片、写入输出目录并查看预览。原有文件模式按路径离线运行，与桌面窗口状态独立。参考匹配另有离线入口；已获用户授权的实时操作使用 Windows 本机命名管道，不监听网络端口。


## 兼容入口：离线批量方案（v1）
在 Windows x64 的 MSVC 开发环境中安装 Rust 1.89 及 Windows SDK，然后在仓库根目录构建：

```powershell
cargo build --locked --release --bin photo_control
& .\target\release\photo_control.exe --help
```

把下面的请求保存为仓库根目录的 `photo-control-request.local.json`。示例使用仓库中的合成测试图，处理自己的照片时将 `source` 换成原片路径。

```json
{
  "source": "fixtures/exposure_reference_input.png",
  "output_dir": "photo-control-results/run-001",
  "preview_long_edge": 1600,
  "variants": [
    { "name": "baseline" },
    {
      "name": "natural",
      "adjustments": { "exposure": 0.30, "highlights": -20 },
      "full_export": false
    }
  ]
}
```

先创建输出目录的父目录，再执行请求。每次使用新的 `output_dir`。请求中使用的相对路径以请求文件所在目录为基准。

```powershell
New-Item -ItemType Directory -Path .\photo-control-results -Force | Out-Null
& .\target\release\photo_control.exe .\photo-control-request.local.json
```

- 一个请求可包含 1–16 个方案。方案名以 ASCII 字母或数字开头，可继续使用 ASCII 字母、数字、`-` 和 `_`，最多 64 字符，名称按大小写不敏感规则去重。
- `preset` 可指向 `landscape` 参数预设，随后应用 `adjustments`。曝光步进为 0.05 EV。其余参数采用 Chromora 自身的字段名与范围。[调整参数](../src/core/settings.rs) · [局部蒙版](../src/core/masks.rs)
- 每个方案生成 `preview.png` 和 `edit.chromora`。查看候选预览后，可从 `response.json` 取该方案的完整 `settings` 用于下一轮 `adjustments`。设 `full_export` 为 `true` 可同时输出完整分辨率的 RGB16 PNG 和质量参数 96 的 JPG。
- 成功响应会写到标准输出及输出目录的 `response.json`。核对退出码为 `0`、`success` 和 `source_unchanged` 为 `true`，以及输出文件存在且可读。工程引用原片，可在桌面版打开继续调整。

仓库附带 Chromora 自行编写的富士、理光风格参数。CLI 可将参数文件填入 `preset`。桌面版可在“风格”中直接打开单个 JSON，或将风格包复制到“项目”面板显示的数据目录下的 `数据/预设` 并刷新预设列表。[参数文件与来源清单](../recipes/chromora-film-styles-v1/)

## 离线参考调色

使用 `photo_control match REQUEST.json`。此入口不需要打开窗口，不会写回输入照片。输出目录必须是未使用的新目录，其父目录应已存在。相对路径以请求文件为基准。

```json
{
  "source": "portrait.png",
  "reference": "reference.png",
  "output_dir": "results/match-001",
  "mode": "style",
  "strength": 0.7,
  "locked": ["exposure"],
  "adjustments": { "exposure": 0.3 },
  "preview_long_edge": 1000
}
```

- `style`：跨图适配冷暖、明暗和颜色，不保证重现构图、光源或像素，也不输出相似百分比。
- `paired`：同一底片与参考成片。只有画面有可靠对应关系时才应使用；指标来自可比较区域，不代表找到了作者使用的唯一一组参数。
- `copy`：从保存参数的兼容配方、预设或 Chromora 工程复制选定的 `fields`。本模式用 100% 强度，不根据照片猜数值；多照片源工程指定 `source_photo_id`。
- `auto`：由匹配核心判断是否具备可靠的同图条件，不依靠相同文件名或单一尺寸判断。

匹配输出的是原生可编辑参数。保存结果后，工程仍需要目标原片与原本依赖的资源；参考图不是完成结果的永久依赖。

## 连接桌面工作台（Windows x64）

先在 Chromora 的「项目 → 外部智能体」中开启会话并选择权限。只有开启后的当前工作台接受请求；应用关闭后不要使用以前的会话。会话 ID 只应交给本机受信任的客户端，不要贴到公开讨论或日志。读取缩略图若获授权，客户端仍可能把图像交给自己的模型服务。

- 用命令行：`photo_control live REQUEST.json`。请求含 `version: 2`、`workspace_id`、唯一 `request_id` 与 `action`。
- 用 MCP：让客户端以 stdio 启动 `photo_control.exe mcp --stdio`。诊断走 stderr，不将提示文字写入协议 stdout。
- 先调用 `get_context`（MCP 工具 `chromora_get_context`），再把返回的 `photo_id` 和 `base_revision` 带入后续请求。不猜窗口、照片或版本。草稿操作还应传入 `draft_id` 与 `draft_revision`。
- 执行 `register_reference` 登记已获准的本机素材，再用 `match_reference` 生成草稿、用 `get_job` 查询。不需要参考图时，可用 `patch_draft` 从当前设置修改明确的字段。用户手动锁定的字段不应被后续智能体覆盖。
- 若返回 `REVISION_CONFLICT`，重新读取当前状态再决定如何修改，不应直接重试旧值。遇到 `NO_WORKSPACE` 时不会隐式操作另一个窗口或改写磁盘上的工程。
- 草稿可预览、修改和取消；应用采用会话所授权的方式完成。最终应用的参数可用普通编辑历史撤销和重做。

例：读取已明确选定的工作台。用实际会话 ID 替换示例值；后续每个新请求使用唯一的 `request_id`。

```json
{
  "version": 2,
  "action": "get_context",
  "request_id": "context-01",
  "workspace_id": "REPLACE_WITH_SESSION_ID"
}
```

外部控制不等于系统权限。默认不开启；实时接口不提供执行系统命令、覆盖原片或任意路径读写的能力。

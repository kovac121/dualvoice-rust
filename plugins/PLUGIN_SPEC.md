# Voice Assistant 插件规范（Agent 友好版）

> 本文件面向 Coding Agent：读完本页即可在不改动任何核心代码的情况下，生成、校验并测试一个新的桌面软件语音插件。

---

## 1. 一分钟工作流

```powershell
# 1. 抓取目标软件前台窗口特征（不要猜 exe_name / title / class_name）
.\.venv\Scripts\python.exe -m core.plugin_cli inspect-window --delay 3

# 2. 生成标准骨架（纯按键/快捷控制用 L1；需要读本地状态/配置才加 --l2）
.\.venv\Scripts\python.exe -m core.plugin_cli scaffold <plugin_id> [--l2]

# 3. 编写 plugins/<plugin_id>/plugin.yaml、intents.yaml、tests.yaml（及可选 adapter.py）

# 4. 单命令静态校验 + 声明式测试 + 跨插件冲突检查（必须全部通过）
.\.venv\Scripts\python.exe -m core.plugin_cli validate plugins/<plugin_id>
.\.venv\Scripts\python.exe -m core.plugin_cli test
```

---

## 2. 目录结构（零改核心，单目录自包含）

```text
plugins/<plugin_id>/
├── plugin.yaml     # 必需：元信息、动作定义、风险与确认策略、L1 安全原语
├── intents.yaml    # 必需：中文口语句式模板（hassil 语法）与上下文条件 when
├── tests.yaml      # 必需：离线声明式回归测试（正例 + 非目标窗口负例）
└── adapter.py      # 可选：仅 kind: l2 需要
```

目录名必须与 `plugin.yaml` 的 `id` 完全一致（正则 `^[a-z][a-z0-9_]{1,31}$`）。

---

## 3. 安全铁律（`validate` 会机械拦截）

1. **禁止执行字段进语义槽位**：`slots` 和 `lists` 绝不允许出现名为 `cmd`、`path`、`url`、`id` 的字段。
2. **高危动作必须确认**：`risk: high` 或使用 `close_foreground_window: true` 时，**必须**同时设置 `confirm: true` 与 `confirm_prompt`。
3. **L1 仅限安全原语**：`send_keys`（仅白名单键名，最多 4 键组合）、`close_foreground_window`（发 `WM_CLOSE` 优雅关闭）、`macro`（最多 5 步，单步 `delay_ms <= 1000`）、`core_tool`。
4. **L2 静态沙箱审计**：`adapter.py` 禁止导入网络库（`socket/urllib/requests/http/httpx/aiohttp`）、`subprocess`、`ctypes`、`shutil`、`torch`；禁止 `eval/exec`、`os.system`、`shell=True`。所有 OS 操作必须通过注入的 `os_api` 端口完成。

---

## 4. `intents.yaml` 句式语法（基于 `hassil`，原生忽略中文空格）

- `[可选词]`：如 `[请|帮我|麻烦]`、`[当前]`
- `(选项A|选项B)`：如 `(截个图|截图|截屏)`
- `<规则名>`：引用 `rules:` 中定义的片段，如 `<please>`
- `{槽位名}`：捕获槽位；若在 `plugin.yaml` 的 `actions.<id>.slots` 已声明，loader 会自动生成对应的 `wildcard` / `range` / `enum` 词表

### `when` 上下文条件（避免全局冲突的关键）

| 字段 | 含义 |
|---|---|
| `exe_in: ["chrome.exe"]` | 前台进程文件名（小写）匹配 |
| `title_regex: "Steam.*"` | 前台窗口标题正则匹配 |
| `fullscreen: true` | 是否全屏 |
| `tags_all / tags_any / tags_none` | 匹配 L2 探针注入的语义标签（如 `steam:in_game`） |
| `global: true` | 全局生效（尽量少用，避免和其它插件冲突） |

优先级自动按特异度排序：`tags` > `exe_in` > `title_regex` > `fullscreen` > `global`；同特异度下精确句式优先于通配符 `{slot}`。

---

## 5. `adapter.py` 接口（仅 `kind: l2`）

```python
from core.context import ContextSnapshot, WindowInfo
from core.plugins.contracts import ActionResult, ProbeResult

class Adapter:
    def __init__(self, config: dict):
        self.config = config

    def probe_context(self, window: WindowInfo) -> ProbeResult:
        # 只读检查本地状态，返回语义标签与只读展示 facts（不要阻塞）
        return ProbeResult(tags=frozenset(), facts={})

    def execute(
        self,
        action: str,
        slots: dict,
        context: ContextSnapshot,
        os_api: object,
    ) -> ActionResult:
        # 仅调用 os_api.launch / activate / send_keys / close_window / process_running
        return ActionResult("ok", "操作已完成")
```

参考样板：`plugins/core_system/`（L1）与 `plugins/steam/`（L2）。

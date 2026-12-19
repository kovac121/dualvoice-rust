# 语音操作电脑 — 设计文档

> 本文档分两层：
> **第 0 节 = 设计哲学（不变量 / 宪法）**，不随实现改动；
> **第 1 节起 = 架构与实现（法律）**，可反复修订。
> 修改本文档时，若与第 0 节冲突，须先显式修订哲学并写明理由，否则**以哲学为准**。
> 所有修订记入文末《变更记录》，并区分「哲学修订」与「一般修订」。

---

## 0. 设计哲学（不变量）

> 哲学修订 v1：初版使用耳机麦克风和点击开始/停止，解除原则 13 对 PTT 的限定；保留显式采集、可取消和无隐藏接管。

> 哲学修订 v2：用户明确允许仅连接 `127.0.0.1` 的本机 llama-server，作为离线进程通信；外网、局域网连接及云端回退仍禁止。

### 0.1 原则

每条原则 = 一句主张 + 一条「因此我们怎么做」的推论。

1. **模型是耗材，接口才是资产。**
   推论：所有模型走适配器；主循环永不出现 `if model == "xxx"`；换模型 = 改配置，不改逻辑。

2. **完全离线（离线优先）。**
   推论：所有推理与执行在本地完成，不依赖任何云服务（无 OpenAI/Groq/edge-tts/Google 搜索等回退）；仅允许 `127.0.0.1` 的本机 llama-server 进程通信，禁止外网和局域网连接；网站动作的连接范围另行确认，当前不启用。

3. **最小依赖、最小驻留。**
   推论：尽可能少依赖；ASR/VAD 纯 CPU、无 torch；只有 LLM 上显存；常驻内存与显存都要小。

4. **契约稳定，外围易变。**
   推论：越靠近 `contracts` 越不变，越往外（工具 / 适配器 / 提示词 / GUI）越可动；改动优先落在外围。

5. **LLM 只做语义，不做执行。**
   推论：LLM 只输出「工具名 + 语义槽位」，**绝不输出**路径 / 命令 / URL / ID；目标解析由执行器自己查。

6. **快路径优先，LLM 是兜底。**
   推论：能确定性命中的绝不调 LLM；延迟靠"少算"而非"算得快"。

7. **确定性优先于「智能」。**
   推论：高频、明确、高危走规则 / 模板；只有不确定性才交给概率模型；可预测 > 花哨。

8. **一切输入不可信。**
   推论：语音与 LLM 输出都视为不可信；执行器负责 校验 → 归一化 → 目标解析 → 策略检查 → 结果验证；进程启动一律参数数组，**禁 `shell=True`**。

9. **未知即安全降级。**
   推论：未知软件只允许低风险动作（启动 / 激活 / 搜索），绝不删除 / 卸载；四级兜底。

10. **声明式优于代码。**
    推论：能 YAML 表达的绝不写脚本；L0 → L1 → L2 逐级下沉，只有真需要才落 Python。

11. **配置属于用户，永不被覆盖。**
    推论：`base_index` 可重扫，`user_overrides` 永远最高且永不被自动改写。

12. **一切可观测、可回放。**
    推论：每阶段留 trace 与延迟；出错先回放录音——很多"未知软件"其实是识别错了。

13. **处处可打断。**
    推论：仅在用户显式开启的录音会话中采集，停止后提交、取消则丢弃；初版点击开始/停止，PTT 为后续可选入口；慢操作先回执后完成；歧义就追问。

14. **松耦合、可单测。**
    推论：每层可独立替换、可 mock（VM 上跑逻辑与异常注入）。

15. **渐进式（YAGNI）。**
    推论：先跑通最小闭环；P0 不提前实现 P2。

### 0.2 反模式（明确不做）

- 不做云端依赖（任何云 ASR/LLM/TTS/搜索）。
- 不做"万能通用 agent"（无限自主规划）。
- 不让 LLM 直接执行命令 / 拼 shell 字符串。
- 不把 torch 引入 ASR/VAD 链。
- 不做隐藏的后台接管（一切动作可观测、可回放、可打断）。
- 不为了"以后可能用到"提前实现 P2/P3 的抽象。

### 0.3 哲学影响评估

**裁决优先级**（两条原则冲突时，左侧赢）：

```
安全(8/9/5)  >  离线/隐私(2)  >  最小依赖(3)  >  契约稳定(4)
             >  确定性/快路径(6/7)  >  可观测(12)  >  渐进(15)
```

**主要张力与化解**：

| 张力 | 化解 |
|---|---|
| 完全离线 ↔ 能力上限 | 接受本地模型上限；不引入云回退；用兜底 / 追问补覆盖 |
| 最小依赖 ↔ 多后端可替换 | 抽象零依赖；**默认只装一种实现**，其余按需 |
| 快路径 / 确定性 ↔ 自然语言灵活 | 规则先行、LLM 兜底；歧义即追问 |
| 处处可打断 ↔ 简单串行执行 | 执行层加取消 / 超时 / 锁，用复杂度换体验 |
| 渐进 YAGNI ↔ 预留可替换 | 在 contracts 留接口，**但不实现** |

**质量属性损益**（↑ 好 ↓ 差）：

| 属性 | 方向 | 主因 |
|---|---|---|
| 延迟 | ↓↓ | 快路径、流式预跑、少依赖 |
| 内存 / 显存 | ↓↓ | 无 torch、仅 LLM 上显存 |
| 安全 | ↑↑↑ | LLM 不执行、无 shell、未知降级 |
| 隐私 | ↑↑↑ | 完全离线 |
| 可测性 | ↑↑ | 契约 + mock + 回放 |
| 可扩展性 | ↑（声明式）/ 受限于最小依赖 | L1 YAML 好，多模型要克制 |
| 开发速度 | 初期 ↓、后期 ↑ | 约束严格，但契约稳后接入极快 |
| 自然语言覆盖 | 需兜底补偿 | 确定性优先 ⇒ 规则覆盖率是短板 |

### 0.4 可验证方式（进 CI，让哲学可失败）

| 哲学 | 机械检查 |
|---|---|
| 模型耗材化 | `grep -rE 'model\s*==' core/ main.py` 必须为空 |
| 最小依赖 / 无 torch | 依赖树断言 + `import torch` 守护测试 |
| LLM 不做执行 | 校验口语 schema / GBNF 不含 `cmd` / `path` / `url` / `id` |
| 不可信输入 | 测试 `subprocess` 永不以 `shell=True` 调用 |
| 用户配置不覆盖 | 测试 merge 从不写 `user_overrides` |
| 完全离线 | 测试内 monkeypatch socket，拒绝外网/局域网连接，仅放行配置指定的 `127.0.0.1` llama-server；拒绝重定向与代理绕行 |
| 未知降级 | 对未登记应用断言仅允许白名单动作 |

> 落地位置：`bench/test_philosophy.py`（P2 起）。

---

## 1. 目标与硬约束

### 1.1 目标

做一个**本地、离线、低延迟**的语音操作电脑软件：初版用户点击开始录音，通过耳机麦克风说一句话，再点击停止提交，系统理解意图、在电脑上执行动作、并给出语音回执。

### 1.2 硬约束

| 约束 | 含义 |
|---|---|
| 小体积 | 依赖尽可能少，安装尽量轻 |
| ASR/VAD 纯 CPU、无 torch | 语音识别与端点检测不占显存、不引入 PyTorch |
| LLM 独占 GPU | 唯一上显存的组件 |
| 完全离线 | 全链路无网络出口 |
| 端到端 0.3 ~ 0.5s（**待 S1 实测**） | 快路径命中约 0.3s；数字在 S1 spike 后回填 |

### 1.3 非目标

- 不做多轮复杂对话 / 开放式问答（超出"操作电脑"范围）。
- 不做屏幕视觉理解（截图点按）——留作远期，不进入主线。
- 不做跨平台（先锁定 Windows 10/11）。

---

## 2. 总体架构

应用名称解析的首版扩展见 [英文应用名计划](plan/english-app-names.md)：确定性名称优先，不确定时通过独立纠错适配器向同一本机 LLM 提交原文、全机名称和少量已确认例子；宿主核验语义建议并合并前三候选，概率建议及反馈缓存均须显式确认。`LivePipeline` 管理限时单次选择、完整索引的语音分页找回与执行前重扫；`NameFeedback` 独立保存文本选择样本，不改用户别名。界面每轮仍显式开始/停止录音；模型、OS、执行校验边界不变，排序训练留待采样验收。

主链路是「采集 → 会话控制/VAD → ASR → 归一化 → 检索 → LLM 意图解析 → 路由 → 执行 → 回执」，两侧挂「配置与发现」和「日志与评测」两条支撑链，所有模型通过适配器接口接入，可随时替换。

```mermaid
flowchart LR
  subgraph A["支撑链 A：配置与发现"]
    cfg["GUI 配置器"] --> scan["扫描器"]
    scan --> base["base_index.json"]
    scan --> ovr["user_overrides.yaml"]
    base --> merge["合并"]
    ovr --> merge
    merge --> idx["app_index.json（热加载）"]
  end

  mic["耳机麦克风 + 点击录音"] --> vad["VAD"]
  vad --> asr["ASR"]
  asr --> norm["归一化 + 别名"]
  norm --> retr["检索 top-k"]
  retr --> llm["LLM 意图解析"]
  llm --> route["路由 + 门控"]
  route --> exec["执行器 L2>L1>L0 + 验证"]

  idx -. 读取 .-> retr
  idx -. 读取 .-> exec

  exec --> tts["TTS / 预渲染回执"]
  tts --> trace["trace JSONL / 延迟面板 / 录音回放 / bench"]
  exec --> trace
```

### 2.1 主链路 9 阶段

| # | 阶段 | 做什么 | 关键实现 | 目标耗时 |
|---|---|---|---|---|
| 1 | 音频采集 | 16kHz 单声道，环形缓冲预分配，不 `concatenate` | `sounddevice` / WASAPI | 30ms |
| 2 | 会话控制 + VAD | 点击开始才采，点击停止提交；VAD 检测有效语音 | 常驻 CPU，<1MB | — |
| 3 | ASR | 转写 + ITN；录音期间**分段伪流式预跑**，停止录音后补尾巴并确认 | `ASRBackend`（流式 zipformer + 非流式 SenseVoice） | 30~80ms |
| 4 | 归一化 | 去语气词、全半角、繁简、别名映射、中文数字 → int | `normalize.py`，模型无关 | <5ms |
| 5 | 检索 | 从 `app_index.json` 模糊匹配，输出 top-4 候选 | `rapidfuzz` | <5ms |
| 6 | LLM 意图解析 | 输出「工具名 + 语义槽位」，**不输出 ID/路径/命令** | `LLMBackend`（llama-server 常驻 + GBNF + 前缀缓存） | 200~350ms |
| 7 | 路由 | 快路径优先；置信度门控；歧义追问；高危拦截 | `router.py` | <5ms |
| 8 | 执行 | 校验 → 归一化 → 目标解析（执行器自己查 ID）→ 策略检查 → 分派 → **结果验证** | `Executor` + 全局锁 + 超时 | 20~200ms |
| 9 | 回执 | 固定话术播预渲染 WAV，动态内容实时合成；慢操作先回执后完成 | `tts.py` + 缓存 | 0~30ms |

**端到端目标：0.3 ~ 0.5s（快路径命中约 0.3s）——该数字为设计假设，待 S1 延迟 spike 实测后回填/修订。**

---

## 3. 契约层与适配器

### 3.1 契约（`core/contracts.py`）

模型的原始输出与归一化结果分开保存，保证可溯源、可回放。

```python
from dataclasses import dataclass, field

@dataclass
class ASRResult:
    text: str                 # 归一化前的原始转写
    model: str                # 来源，如 "sensevoice-small" / "zipformer-zh-int8"
    mode: str                 # "streaming" | "offline"
    latency_ms: float
    raw: dict = field(default_factory=dict)   # token/置信度/时间戳等

@dataclass
class Decision:
    tool: str                 # 语义工具名，如 "launch_app"
    slots: dict               # 语义槽位，如 {"app": "浏览器"}
    confidence: float
    source: str               # "fastpath" | "llm" | "clarify"
    model: str = ""
    llm_raw: str = ""         # LLM 原始输出，便于回放
```

> 硬约束：`Decision` / 工具 schema 中**不得**出现 `cmd` / `path` / `url` / `id` 字段。
>
> 跨语言约定：契约与所有落盘数据（`Decision` / `ASRResult` / `app_index` / `config`）一律用 **JSON / JSONL + `schema_version`** 表达，便于将来的 Rust 宿主直接读写（见第 9 节）。

### 3.2 适配器接口（`core/backends/base.py`）

```python
class ASRBackend(Protocol):
    def warmup(self) -> None: ...
    def push_frame(self, pcm: bytes) -> str | None: ...   # 流式增量文本
    def finalize(self, pcm: bytes) -> ASRResult: ...       # 停止录音后确认

class LLMBackend(Protocol):
    def warmup(self) -> None: ...
    def parse(self, text: str, tools_schema: dict, context: dict) -> Decision: ...

class TTSBackend(Protocol):
    def warmup(self) -> None: ...
    def synth(self, text: str) -> bytes: ...               # 返回 WAV 字节
    def prerender(self, phrase_id: str, text: str) -> None: ...
```

- 各实现放 `core/backends/*.py`，通过**注册表工厂**按 `config.yaml` 选择。
- `warmup()` 用于预先加载模型、预热 llama 前缀缓存、预渲染固定话术。

### 3.3 三条硬约束

1. 主循环不出现 `if model == "xxx"`。
2. LLM schema 里不出现 `cmd` / `path` / `url`。
3. 进程启动一律参数数组，禁用 `shell=True`。

---

## 4. 主链路逐阶段设计

### 4.1 音频采集（1）

- 16kHz、单声道、16-bit PCM。
- 启动时**预分配环形缓冲**，采集线程只做写入，**不做 `np.concatenate`**（避免 GC 抖动）。
- 后端优先 `sounddevice` + WASAPI（独占/回环可选）。
- 采集线程与主循环解耦：通过无锁环形队列传递。

### 4.2 会话控制 + VAD（2）

- **初版点击控制**：点击开始采集，点击停止提交；取消或关闭窗口丢弃当前录音。键盘 PTT 后续可选，手柄非初版依赖。
- **Silero VAD 兜底**：负责端点检测、裁掉首尾静音、防误触；常驻 CPU，模型 <1MB。
- 会话控制与 VAD 职责分离：按钮决定"何时开始/结束"，VAD 决定"哪段是有效语音"。
- 采集由音频输入适配器提供，VAD 使用 sherpa-onnx 内置 Silero，无 torch。初版不自动监听或按静音自动提交。
- 初版最小录音窗口提供输入设备选择、开始、停止、取消和状态显示，不包含 P2 配置器。UI 只发送会话事件，不阻塞推理。
- 支持默认输入或显式选择耳机麦克风；设备断开即取消并提示，不静默换麦克风。格式转换为约定 PCM，不支持则报错。

### 4.3 ASR 双路伪流式（3）★

设计目标：**录音期间就有中间结果（低延迟感）**，**停止录音后瞬间用非流式模型做一次权威确认（高准确率）**。两路同源（均来自 `sherpa-onnx`，共用 onnxruntime），无需 torch。

| 路径 | 模型 | 触发 | 作用 |
|---|---|---|---|
| 流式 | `streaming-zipformer-zh-int8`（`OnlineRecognizer`） | 录音期间逐帧 | 出中间文本，供 UI/预判 |
| 非流式 | `SenseVoiceSmall`（`OfflineRecognizer`） | 停止录音后瞬间 | 对整段音频做一次确认，覆盖/校准流式结果 |

```mermaid
sequenceDiagram
  participant U as 用户
  participant PTT as 会话控制/VAD
  participant S as 流式 zipformer
  participant O as 非流式 SenseVoice
  participant C as 主链路

  U->>PTT: 点击开始录音
  loop 录音期间
    PTT->>S: push_frame(pcm)
    S-->>C: 增量文本（可选展示）
  end
  U->>PTT: 点击停止录音
  PTT->>S: finalize() → 流式最终文本
  PTT->>O: finalize(整段 pcm) → 权威文本
  O-->>C: ASRResult(mode="offline", model="sensevoice-small")
  Note over C: 以非流式结果为准；流式结果仅作预判/兜底
```

- 适配器只暴露 `warmup / push_frame / finalize`，流式与非流式的差异封装在 `finalize` 内部，**主链路无分支判断**。
- 非流式失败 / 超时 → 回退到流式最终文本（可用性兜底）。
- ITN（逆文本归一化：数字、单位）在归一化阶段处理，模型无关。

### 4.4 归一化（4）

`core/normalize.py`，模型无关（模型专属纠偏放各自 adapter 内）：

- 去语气词 / 口头禅（"那个"、"帮我"）。
- 全角 ↔ 半角、繁 → 简。
- 别名映射（"小破站" → "B站"）。
- 中文数字 → int（"三" → 3）。
- 目标 `<5ms`。

### 4.5 检索（5）

- 对 `app_index.json` 做 `rapidfuzz` 模糊匹配，输出 top-4 候选。
- 输出包含：匹配分、来源（base / override / discovered）、候选 ID。
- 检索结果供路由做快路径判定与门控。

### 4.6 LLM 意图解析（6）

- 后端：`llama-server` 常驻 + **GBNF 语法约束** + 前缀缓存。
- 输入：归一化文本 + 检索候选 + 工具 schema（由各工具自声明自动生成）。
- 输出：`Decision(tool, slots, confidence)`；**不得包含执行细节**。
- 输出后按顺序检查结束原因、唯一结果/调用及结构完整性、工具白名单、槽位类型和范围；全部通过才交给后续路由、目标解析及执行策略。正文碰巧完整也不能接收`length`或缺少结束原因的响应。
- 确定性校验只验证、拒绝和分流：不补槽位、不从候选猜目标、不替换工具、不裁剪越界值、不修复JSON/XML或补全截断动作。异常不执行，使用失败回执请求重新说明；完整合法的零调用状态才选择对应追问/拒绝模板。形式通过不表示意图正确，不新增第二模型猜测纠正。
- `warmup()` 预热：加载模型、预热系统提示前缀、跑一次空请求。
- 目标 200~350ms。

### 4.7 路由（7）

`core/router.py`，`<5ms`：

1. **快路径**：高频模板 + 检索高分命中 → 直接构造 `Decision`，**跳过 LLM**。
2. **置信度门控**：低于阈值 → 判为不确定。
3. **歧义追问**：多个候选接近 → 生成追问话术（"你说的是一还是二？"）。
4. **高危拦截**：命中高危动作（删除 / 卸载 / 关机等）→ 强制二次确认或直接拒绝。

### 4.8 执行器（8）

`core/executor.py`：校验 → 归一化 → **目标解析（执行器自己查 ID/路径）** → 策略检查 → 分派 → **结果验证**。

- 全局串行锁 + 超时；慢操作异步 + 先回执。
- 目标解析只发生在执行层（LLM 不知道路径）。
- 结果验证：检查进程是否起来 / 窗口是否激活 / 动作是否生效。
- 三级能力 `L2 > L1 > L0`（见第 5 节）。

### 4.9 回执（9）

`core/tts.py`：

- 固定话术（"已打开"、"没找到"）→ **预渲染 WAV 缓存**，播放 0 延迟。
- 动态内容（应用名）→ 实时合成（Piper 候选）。
- 慢操作：先播"正在打开…"，完成后播结果。
- TTS 后端通过 `TTSBackend` 适配器抽象（Piper 待定）。

---

## 5. 执行层三级能力

| 层级 | 覆盖 | 是否需要 per-app 配置 |
|---|---|---|
| **L0 通用原语** | 启动进程、窗口激活、快捷键、全局媒体键、音量、剪贴板 | 否，覆盖约 70% 需求 |
| **L1 声明式配置** | 启动方式（path/protocol/app_id/lnk）、窗口正则、能力声明 `capabilities` | 一段 YAML，无代码 |
| **L2 适配器插件** | Jellyfin API、Steam 协议等需查 ID / 查状态的 | 写 Python，`supports()` 自动匹配 |
| **兜底** | 打开应用 + 搜索框 / 开始菜单搜索 / 明确告知未找到 | 否 |

**未知软件四级兜底**：主索引 → 自动发现缓存 → 实时查注册表 / 开始菜单 → 提示并建议去 GUI 添加。未知软件**只允许低风险动作**（启动 / 激活 / 搜索），绝不执行删除卸载类操作。

---

## 6. 配置与发现链（支撑链 A）

```mermaid
flowchart LR
  menu["开始菜单 .lnk"] --> scan["扫描器"]
  reg["注册表 App Paths"] --> scan
  steam["Steam libraryfolders"] --> scan
  uwp["UWP Get-AppxPackage"] --> scan
  scan --> base["base_index.json（可重扫）"]
  user["user_overrides.yaml（手改，永不覆盖）"] --> merge["三层合并"]
  base --> merge
  merge --> idx["app_index.json（运行时）"]
  gui["GUI 配置器"] -->|Diff 确认| merge
  idx -->|watchdog 热加载| runtime["主链路 / 执行器"]
```

- **扫描器**：开始菜单 `.lnk` + 注册表 `App Paths` + Steam `libraryfolders` + UWP（`Get-AppxPackage`）。
- **三层合并**：`base_index.json`（可重扫）+ `user_overrides.yaml`（用户手改，永不被覆盖）→ `app_index.json`（运行时）。
- **GUI**：分类树 + 表格（名称 / 类型 / 启动 / 控制脚本 / 能力 / 来源）+ 详情编辑 + 重新扫描走 **Diff 确认**（新增 / 消失 / 路径变更逐项勾选）+ 试启动 + 捕获窗口 + 规则建议「采纳」。
- **热加载**：`watchdog` 监听，GUI 保存即生效；读失败保留上一份可用索引。
- **schema 版本与校验**：`config.yaml` / `base_index.json` / `user_overrides.yaml` / `app_index.json` 均带 `schema_version: 1`，加载时用 pydantic / JSON Schema 校验；字段变更须升版本并提供 `migrate_v*_to_v*()`，避免旧文件被静默读错。
- **凭据**：API Key 走 Windows 凭据管理器（`keyring`），不落明文、不进 git。

---

## 7. 日志与评测链（支撑链 B）

- **trace JSONL** 字段：`asr_text / asr_model / asr_ms / llm_raw / llm_ms / resolved / ok / message / total_ms / env`。
- **延迟面板**：各阶段 p50 / p95 + 最近 N 次成功率。
- **录音回放**：排查 ASR 错识别（很多"未知软件"其实是识别错了）。
- **bench**：`bench_asr.py`（CER + 延迟，用预录 wav + `golden.jsonl`）、`bench_llm.py`（工具 / 目标 / 参数准确率）、`bench_e2e.py`。
- **失败聚合**：`status != ok` 的记录就是"该补配置的清单"。
- **隐私与保留期**：录音与转写可能含敏感内容，需设保留期、一键清除、敏感字段不入日志（见第 9 节）。
- **测试策略**详见 [`testing.md`](testing.md)（分层、测试替身、`golden.jsonl`、错误分类）。

---

## 8. 目录结构

```text
voice-assistant/
├── docs/  design.md  testing.md  reuse.md  adr/
├── config.yaml / configs/*.yaml     # 多模型组合
├── core/  contracts.py  os_api.py  backends/  normalize.py  retrieve.py  router.py  executor.py  tts.py
├── tools/ base.py  launch.py  play_media.py  media_control.py  volume.py ...
├── adapters/ base.py  jellyfin.py  steam.py ...
├── prompts/  grammar/               # 每个模型一套
├── index/  base_index.json  user_overrides.yaml  app_index.json  apps/*.yaml
├── gui/    main.py  diff_dialog.py
├── tests/  unit/  contract/  integration/  fakes/
├── corpus/ *.wav + golden.jsonl
├── bench/  bench_asr.py  bench_llm.py  bench_e2e.py  test_philosophy.py
├── logs/
└── main.py                          # 只依赖抽象接口
```

**解耦映射**：

| 文件 | 职责 |
|---|---|
| `core/contracts.py` | `ASRResult` / `Decision`（带 `model`、`raw` 溯源字段） |
| `core/os_api.py` | OS 端口 / 接缝（`SystemController`），真实现打 win32，测试用 Fake |
| `core/backends/base.py` | `ASRBackend` / `LLMBackend` / `TTSBackend` 抽象接口（含 `warmup`） |
| `core/backends/*.py` | 各模型适配器 + 注册表工厂 |
| `core/normalize.py` | 模型无关清洗（模型专属纠偏放各自 adapter 内） |
| `core/retrieve.py` | 模糊检索 |
| `core/router.py` | 快路径 + 门控 + 歧义 + 高危 |
| `core/executor.py` | 调度、超时、串行锁、审计 |
| `tools/*.py` | Tool 基类 + `REGISTRY`，schema 由工具自声明并自动生成给 LLM |
| `adapters/*.py` | `AppAdapter`，`supports()` 决定 GUI 里"有无控制脚本" |
| `config.yaml` | 全部模型选择与参数，换模型只改配置 |

---

## 9. Python 原型 → Rust 生产边界

**已确定：先用 Python 跑通逻辑，再以 Rust 重写宿主并打包。** Python 的定位是「逻辑原型 + 端口验证器」，不是最终交付物；因此不在 Python 侧过度投入打包/CI。

**分层边界（重写时逐层替换，不重写逻辑）：**

| 层 | Python 原型 | Rust 生产 | 跨界契约 |
|---|---|---|---|
| 纯逻辑（normalize / retrieve / router） | 先写 | 可重写或搬 | 无（同输入同输出） |
| 执行 / OS 层 | 端口实现（pywin32） | `windows` crate | 端口接口 `SystemController` |
| 音频 / 热键 | `sounddevice` / `keyboard` | `cpal` / `rdev` | 端口接口 |
| ASR / VAD / TTS | sherpa-onnx py 绑定 | sherpa-onnx C/Rust 绑定 | 模型无关 |
| LLM | llama.cpp server | llama.cpp | HTTP + GBNF（不变） |

**重写不回归的保证：**

- 跨边界数据一律 **JSON / JSONL + `schema_version`**（`Decision` / `ASRResult` / `app_index` / `config`）。
- 端口用**行为契约**描述方法语义，不用 Python 特有写法写死。
- **`corpus/golden.jsonl` + 端口契约 = 重写时唯一复用的验证资产**；Rust 版实现同样的端口、读同一份 goldens，即可跑同一套 L3–L7（见 [`testing.md`](testing.md)）。

> 选型注意：`keyboard`（Python）与 Rust 侧热键库都属键盘钩子，**杀软误报**在两种实现下都存在，选型时按"是否被 AV 拦"筛。

---

## 10. 里程碑

当前验证版见[最小实现计划](minimal-implementation.md)：采用 Tkinter 最小窗口、单路 SenseVoice 和 SAPI 回执；工作子进程隔离阻塞推理，属于 S1/S3 验证方案，尚未证明为生产并发模型。ADR-0002 的进程内接口仍用于模块解耦，其单进程假设需在实验后复核。

实施前先完成模块拆分和逐模块测试规格，再进入下列实验与实现阶段。模块职责、依赖、实施顺序及对应测试入口见 [`modules/README.md`](modules/README.md)。此拆分不改变既有架构和设计哲学。

```text
P0.5 Spike（先于编码，各有可失败验收标准）
    S1 延迟纵切：点击录音（耳机麦克风）→ASR→(假)LLM→TTS 实测 p50/p95 → 回填/修订 0.3~0.5s 预算
    S2 威胁模型 + 执行器最小实现：未知应用仅安全动作；破坏性动作被拦；审计写 JSONL
    S3 并发原型：asyncio vs 线程 + 有界队列 + 取消；能中途"打断"且无死锁
    S4 双路 ASR A/B：流式(RAM/复杂度) vs 体感 → 结论「保留 or 砍掉」
P0  contracts + os_api 端口 + backends 骨架 / L0 通用原语 / 扫描器 / Executor 主流程
    tests/fakes + 集成(全假) 链路打底
P1  快路径 + 预渲染回执 + VAD 裁边 + Session 复用 + 预热保活
    延迟面板 + 录音回放（调参必需，别往后放）
P2  ASR 伪流式预跑 / GUI 配置器 + Diff / L2 适配器（Jellyfin、Steam）
    bench/test_philosophy.py + golden 基准
P3  口述注册 / 凭据加密 / 配置导入导出 / bench 集成 / 多套配置切换
    → Rust 重写宿主并打包
```

**测试分工**：

- **VM**（快照 + mock server）：测逻辑、异常注入、回归。
- **实体机**：测延迟、显存、VAD / 回声、耳机麦克风与点击录音；后续另测 PTT。

---

## 11. 风险与对策

| 风险 | 说明 | 对策 |
|---|---|---|
| Python 3.13 兼容 | torch / 部分语音包对 3.13 支持差 | 新建 **3.11/3.12 venv**（本项目本就不引入 torch） |
| 8GB 显存 | LLM 与其它 GPU 程序抢显存 | LLM 独占；量化的中小模型；预热保活避免反复加载 |
| VM GPU 直通 | VM 内难以使用独显 / 音频 / 全局热键 | 逻辑测试放 VM；延迟 / 音频 / PTT / LLM 放实体机 |
| 回声 / VAD 误触 | 回执播放被麦克风采集 | 回执期间暂停采集；AEC；VAD 门限调优 |
| 流式 vs 非流式不一致 | 两路结果冲突 | 以非流式为准，流式仅作预判 / 兜底；S4 验证是否值得 |
| 自然语言覆盖窄 | 确定性优先导致规则覆盖不足 | 快路径 + 追问 + 四级兜底补偿 |
| **延迟预算未验证** | 0.3~0.5s 为设计假设 | **S1 spike 实测**后回填；不达标则修订目标 |
| **执行层安全** | 最高危面，机制待落 | **S2 威胁模型**；权限/审计/降级成文 |
| **并发模型未定** | ≥6 个并发主体 | **S3 原型**；成文 `runtime.md` |
| **Rust 重写成本** | 全量重写昂贵 | 端口/接缝隔离，重写宿主层而非逻辑；goldens 复用 |
| 配置 / 索引静默失效 | schema 变更导致误读 | `schema_version` + 校验 + 迁移 |
| 杀软误报 | `keyboard` 等键盘钩子类库 | 选型按"是否被 AV 拦"筛；预留替代库 |

---

## 12. 变更记录

> 规则：一般修订记流水；**哲学修订**须单独标注「哲学修订 vX：原因」。

| 日期 | 版本 | 类型 | 说明 |
|---|---|---|---|
| 2026-11-07 | v0.9 | 一般修订 | 实施英文应用名称纠错适配器、前三候选、限时语音选择/全索引找回及独立文本反馈缓存；仅宿主确认后执行；不改设计哲学、旧模型验收锁或意图提示词 |
| 2026-11-07 | v0.8 | 一般修订 | 新增 execute 模式：GUI 子进程接入真实 Assembly，Windows 端口补快捷方式/UWP/激活/音量/媒体与三态验证；Assembly 增文本与阶段耗时及外部取消；未改哲学、未启用 L1/热加载 |
| 2026-10-22 | v0.7 | 一般修订 | 明确意图输出后的确定性检查顺序及禁止猜测修复；JSON后端核验结束原因/唯一结构，执行器在目标解析前重验语义槽位；原生严格接收门保留bench隔离，不改变哲学或启用真实执行 |
| 2026-10-17 | v0.6 | 哲学修订 v2 | 用户明确允许仅 `127.0.0.1` 本机 llama-server 通信；禁止外网、局域网和云回退，网站动作暂不启用 |
| 2026-10-17 | v0.5 | 一般修订 | 保存最小实现计划及验证版工作进程边界，尚未编码或实测；不修改设计哲学 |
| 2026-10-17 | v0.4 | 哲学修订 v1 | 用户明确初版点击开始/停止并使用耳机麦克风；修订原则 13，新增最小录音窗口、设备选择与测试，PTT 为后续可选 |
| 2026-10-17 | v0.3 | 一般修订 | 补充实现前模块拆分与测试规格入口；保留既有阶段、架构和哲学，尚未编码或执行测试 |
| 2026-10-13 | v0.1 | 初稿 | 建立哲学（含离线）与总体架构；确定双路伪流式 ASR、自研 in-process contracts、sherpa-onnx 为 ASR/VAD 底座 |
| 2026-10-13 | v0.2 | 一般修订 | 新增第 9 节「Python 原型 → Rust 生产边界」；延迟目标标注为**待 S1 实测**；索引/配置加 `schema_version`；新增风险（延迟未验证/执行层安全/并发/Rust 成本/schema 静默失效/杀软误报）；里程碑加 P0.5 Spike；目录加 `tests/`、`docs/adr/`、`core/os_api.py`；引用 `testing.md` |

## 验证版实现补充（2026-10-17）

最小版使用 Tkinter 主线程、sounddevice 回调和单个串行工作子进程；进程队列容量 1。输入原生采样率由 sherpa 特征流转换。当前实现及未验收项见 minimal-results.md。

一般修订：2026-10-17 增加最小验证版进程隔离及音频端口实现说明，不修订设计哲学。

一般修订：2026-10-17 取消通过进程 Event 通知，主线程轮询等待最多两秒，必要时终止，旧进程退出后重启；模型及 SAPI 初检见 minimal-results.md。

一般修订：2026-10-17，最小验证版ASR解码前增加可配置近静音能量门控，保留通过音频全长，不实现VAD裁边；预热仍执行实际解码。能量门控不是语音分类器，噪声及轻声边界待主机验收。新增显式本地WAV回放诊断入口，不默认保存音频。无哲学修订。

一般修订：2026-10-17，界面新增默认关闭的诊断录音勾选项，在开始时固定本次选择；有效会话收到识别结果后保存提交PCM与转写到corpus/diagnostics（git忽略）。取消会话不保存，原始采样率保留。保存失败仅提示，不阻止正常回执。

一般修订：2026-10-17，SenseVoice language通过配置传入，缺省保留自动判语言；当前中文验收配置设zh。两份正常/连读样本对照结果见minimal-results.md，无哲学修订。

### M02 P0 一般修订（2026-10-17）

索引实施入口为 core/index.py 与 core/discovery.py；显式 casefold key 去重，固定来源优先级，base 后覆盖、user 最高完整条目替换；安全 YAML/JSON 读取并生成 frozen 快照。Windows 枚举 UWP 使用 Get-StartApps 返回 manifest-backed AUMID；来源失败记录并保留其余来源。热加载与 GUI 仍按后续阶段实施。详见 modules/02-index.md。

### 模块实施一般修订（2026-10-17）

M01 增加 schema_version 往返、语义槽位验证、后端工厂与结果验证端口；M05 复用本地 OpenCC，M06 复用 RapidFuzz；M07 通过模型配置的提示词及 llama-server JSON Schema 约束生成语义 Decision（由服务器转为语法约束，仍独立校验）。M08 将 Decision/目标快照后串行执行，超时调用继续持锁直到实际返回，禁止把超时解释为已取消；真实 Windows 端口仅安全 `.exe` 启动与可见窗口证据，其余明确不支持。

M03 新增独立 `prepare_audio` 与 CPU Silero 接缝：单声道 PCM16 通过 Python 3.11/3.12 标准库 audioop 统一为16kHz，按语音片段外加200ms留白；未接入 GUI，真实 VAD 尚待验收。M09 固定 SAPI 回执预渲染；M10 `Assembly` 注入外部端口、连接真实中间模块，保留取消与执行状态/回执失败分离，不自动播放或替代原进程监督。M11 默认只记录阶段、状态和耗时，显式读取统计及限定 trace 保留清理，不默认保存转写。各模块适用范围见 modules/；本段不表示全部产品阶段完成。

一般修订（2026-10-17）：新增 `intent-preview` 配置模式，在原串行工作子进程内接入 ASR→归一化→检索→Router/真实LLM→语义预览回执，保留会话编号隔离和取消重启，不实例化执行端口。IPC 保留旧模拟模式三元组兼容，新模式携带回执、意图状态和耗时元数据；GUI显式显示识别文本及未执行预览。MiniCPM5 的禁思考参数和提示词由配置传入。真实模型语义/负例验收失败，不据结构合法开启动作；详见 M07 文档。

一般修订（2026-10-17）：M07诊断增加配置项 `input_format=json|text` 与 `include_schema_in_prompt`，默认保持原JSON输入行为。实验模式将候选上下文与原始用户文本分开，并保留响应JSON Schema强约束，外围请求形式可换而Decision不变。实验未通过独立负例验收，不替换默认配置、不启用执行；工具契约未扩大。

### execute 模式一般修订（2026-11-07）

新增 `core/backends/live.py`：GUI 的 `execute` 模式由独立 worker 子进程构建固定索引快照与真实端口，按每条录音调用 `core/assembly.py:Assembly`，返回结构化元数据；取消事件在阶段间及执行器内合并检查，取消后不投递过期结果。`AssemblyResult` 增加 ASR 文本与阶段耗时，供显示和 metrics；不播放音频、不改变会话/进程监督。

Windows 端口扩展为：受限 `.exe` 参数数组启动、单元素 `.lnk` 经只读解析 + `ShellExecuteExW`、UWP shell 命名空间项、按 exe 基名前置可见窗口、`keybd_event` 派发音量/媒体键。`SystemController.verify` 改为三态：`True` 已核实、`False` 核实失败、`None` 已派发但无法独立核实；`None` 映射为 degraded，禁止以进程创建或按键派发冒充已验证。执行器仍从受信索引解析目标并把完整 `AppEntry` 交给端口；主循环仍无模型名分支，LLM 槽位仍不含 cmd/path/url/id。

新增 `configs/execute.json`（默认不接 LLM，模型就绪后仅加 `llm_config`）与 `index/apps.yaml` 演示条目；`discovery` 可在启动时扫描或只用 YAML。真实麦克风、桌面动作、快捷方式/UWP 与前台锁行为尚未人工验收；L1、索引热加载、确认 TTL 等仍属后续阶段。无哲学修订。


### 一般修订 v0.9（2026-11-07）：执行模式接入中文语义协议

`configs/execute.json`配置`llm_config: configs/llm.task-v3.json`，使用task-v3 Q8、v5提示词及127.0.0.1:18085。`live._create_llm`按协议配置选择适配器，不按模型名分支。评测中文协议迁到`core/backends/explicit.py`供运行与评测共享；中文动作/槽位映射到既有Decision，拒绝结果由confidence=0经Router门控阻止执行，执行器验证不变。旧协议仍为默认，无新增依赖或哲学修订。

`start-execute.ps1`复用已监听服务或隐藏启动本机llama-server，检查health和模型身份后启动语音窗口。只监听127.0.0.1；服务保留供后续运行使用。已开的窗口需重启加载配置。模型正式验收结论不因接入而改变。

启动兼容性补充（2026-11-07）：新增`start_execute.py`，为启用PowerShell签名策略的机器提供直接Python启动入口；参数数组隐藏启动模型服务，检查health/模型身份后启动GUI，`--check`仅检查服务。仅入口兼容性变化，不改架构或系统执行策略。


### 一般修订 v0.10（2026-11-07）：可选内容审计

按用户要求为execute启用独立`audit_path`；保持旧trace仅耗时语义。`core/audit.py`提供按请求关联、逐行即时写入的本地JSONL；Assembly记录输入元信息、原始ASR、归一化、候选、路由、执行及回执。模型端口transport包装记录实际wire请求/原始响应；系统端口包装记录已解析参数和调用结果，包含执行线程及迟到结果。ContextVar隔离同步阶段，系统包装显式持有请求上下文；不在模型schema/Decision添加执行字段，不改变路由或执行策略。请求ID通过GUI和诊断录音旁JSON关联；录音仍显式勾选保存。错误日志best-effort，不自动重试动作。完整字段、隐私范围、强杀与超时限制见[pipeline-logging.md](pipeline-logging.md)。无新增依赖或哲学修订。


### 一般修订 v0.11（2026-11-07）：真实语音回归的路由边界修复

Router在LLM之前拒绝百分比音量表达，现有volume.delta只表示格数，禁止将百分比误换为按键次数。应用快路径仅在最高候选达到阈值时检查候选歧义，低分平局进入语义兜底，高分平局仍追问。没有新增工具或变更Decision单位；别名与默认浏览器待用户明确指定。未改模型权重/提示词，不改变旧配方验收锁。无哲学修订。现场证据及限制见minimal-results.md最新诊断。


### 一般修订 v0.12（2026-11-07）：显式别名与默认浏览器发现

按用户明确偏好，在`index/user_overrides.yaml`配置“梯子”“代理”“ficlash”到FlClash，execute加载用户覆盖且不自动改写。新增可选`default_browser`发现源，启动构建索引时读取Windows当前用户HTTPS UserChoice关联的可执行程序，生成“系统默认浏览器”（别名“浏览器”“默认浏览器”）；默认关联读取失败隔离到snapshot.failures，不猜测替代浏览器。仅提取受信系统配置里的本地exe，丢弃URL占位符及所有命令参数，最终仍走Executor白名单和参数数组启动。已安装的命名浏览器条目不被默认条目覆盖；系统默认改变后需重启窗口刷新固定快照。此源仅在execute配置显式启用，不改变原SOURCES默认值。

检索提示提取支持口头填充词、礼貌前缀、“一下”和句末标点；只改变检索query，不改变送给Router/LLM的原始归一化语义，否定/条件/未来表达不裁为即时命令。未增加联网动作、模型分支或外部依赖，无哲学修订。微信的用户成功观察与程序未获独立验证证据分别记录，不据人工反馈把verify改为成功。


### 一般修订 v0.13（2026-11-07）：单实例窗口恢复与验证证据

Windows端口对无额外参数的启动请求，先尝试恢复唯一的现有目标窗口，避免单实例应用再次启动后只转发到后台；普通exe有参数、快捷方式参数未知或非空时保留原启动语义，不丢弃参数。可见窗口必须匹配完整可执行路径；隐藏主窗口还须无owner/工具窗标记，标题与exe stem匹配且唯一，才尝试ShowWindow/前置。无法确定或前置失败时不假报成功，走原启动/保守验证。

进程查询使用与PROCESS_QUERY_LIMITED_INFORMATION匹配的QueryFullProcessImageNameW。启动验证可依据完整路径匹配的现有可见窗口，而非只盯新启动PID；快捷方式启动器退出本身不足以证明失败，没有目标窗口证据则保持None/degraded。系统审计verify结果附带last_verification证据（原因、PID、句柄、完整路径或未确认原因）。快捷方式COM读操作在线程内成对初始化/释放，适配Executor线程。无模型特判、依赖或哲学修订。


### 一般修订 v0.14（2026-11-07）：面向不同电脑的本地自动适配

用户明确要求实施本机自动扫描/词表/最小候选确认及记住；此次只增加这些已授权能力，不扩展完整P2配置GUI或P3口述注册。新增install-relative资源解析与LOCALAPPDATA/VoiceAssistant个人数据分离；默认execute不加载开发者YAML或F盘路径，个人别名只在明确导入或点击记住时写入，按稳定来源身份绑定当前索引，不信任旧启动路径。扫描坏条目隔离、启动重扫、不可用应用别名失活，缓存和个人配置分离。

AppEntry增加可选identity_hint/personal_aliases（旧构造默认兼容）；AppVocabulary提供NFKC/空格等确定性变体、候选线索与来源。名称唯一确定时执行；模糊/冲突只返回最多4个候选，不允许LLM替用户猜选应用。默认adaptive_names开启，旧研究配方仍可显式选legacy。确认走独立宿主控制消息，120秒单次令牌、会话号、重扫后身份核对及取消检查，不改LLM schema/Decision。单目标受信快照进入原Executor校验；取消、旧会话和过期选择不执行。GUI增加仅本次/记住/都不是，麦克风初选系统默认，仍显式录音。

ASR通过可选configure_vocabulary接口接收同一份本机词表，SenseVoice明确返回无解码偏置，当前仅识别后解析，不宣称声学自适应。分发工具按允许清单导出Python原型资源，不含个人数据，不制作重型安装器；Rust宿主最终打包路线不变。批量检查与人工标注报告分别统计原始识别、解析、询问与误开。实现、数据目录与限制见[local-adaptation.md](local-adaptation.md)。无新增第三方依赖或哲学修订。


### 一般修订 v0.15（2026-11-07）：用户授权的实用GUI扩展

按用户“整套实施”要求，将Tk验证窗口组织为控制台、应用与别名、请求历史、设置与诊断四页。gui.desktop负责展示，gui.data负责有界缓存/历史读取与显式个人设置编辑；main继续持有录音会话、监督、播放及取消。应用列表来自本机索引，别名仍绑定稳定身份，不新增UI直接执行路径或日志重放入口。重扫通过旧worker退出/新worker初始化，只允许空闲或错误状态；GUI不扫描系统或调用模型。

ui.json仅保存麦克风名称/语音回执/诊断保存偏好，类型校验防止损坏值默默开启保存。音频设备可空闲刷新，输入信号只在现有录音回调计算，不增加采集。历史读取限2MB/100请求并关联确认父请求，导出需用户选择路径。修复删除个人别名后缓存残留，以及静音/无音频结果不写耗时记录的问题。GUI模块加入源码分发允许清单。没有新增语音工具、依赖或哲学修订；当前Tk原型路线不改变最终Rust宿主打包决定。详见[gui.md](gui.md)。


### 一般修订 v0.16（2026-11-07）：系统默认输入跟随与显式指定

输入选择区增加“跟随系统默认输入”作为默认模式；不再把启动时枚举的物理设备自动保存为用户选择。用户可以显式选名称和音频接口，ui.json新增input_mode/microphone_api，旧版非空microphone按指定模式兼容。系统跟随每次开始录音时重新解析：Windows可用时使用MME系统输入映射器，否则以device=None打开默认路由；正在录音的流不被设置变化抢切。指定模式按当前枚举重新匹配名称/接口，设备不可用则失败提示，不静默回退别的麦克风。耗时日志增加本次audio_input路由信息。端口选择集中到core/input_devices.py，GUI不改系统默认设置，无新增依赖或哲学修订。

### 一般修订 v0.17（2026-11-07）：英文应用名纠错设计提案

[英文应用名纠错与学习](plan/english-app-names.md)记录拟议的语义纠错、前三候选、语音选择及本地反馈学习流程。该提案待真实录音对照验证，当前运行时仍按 v0.14 的确认机制处理应用名。

### 一般修订 v0.18（2026-12-12）：YAML 声明式路由、窗口感知与 Agent 友好型插件系统（Steam 首发）

按用户重新设计要求：保持现有 ASR（`sherpa-onnx` SenseVoiceSmall）不变，将默认 `configs/execute.json` 切换为无 LLM（`llm_config: null`、0 GPU 显存，保留 `LLMBackend` 为可选兜底），引入窗口/状态感知与基于 `hassil`（`zh-CN` + `ignore_whitespace: true`）的 YAML 声明式插件路由。

- **OS 端口与上下文感知**：在 `core/context.py` 定义 `WindowInfo` / `ContextSnapshot`，在 `core/os_api.py` 与 `core/windows.py` 扩展 `foreground_window`（`pywinctl` + `psutil`）、`send_keys`（`pydirectinput-rgx` 硬件扫描码 + 白名单键名）与 `close_window`（`pywinctl` 优雅 `WM_CLOSE`）、`process_running`（`psutil`）。`core/audit.py` 同步覆盖新端口调用。
- **Agent 友好型插件架构**：新增 `core/plugins/` 与 `core/plugin_cli.py`，所有插件单目录自包含于 `plugins/<id>/`（`plugin.yaml`、`intents.yaml`、`tests.yaml`、可选 L2 `adapter.py`），零改动核心即可自动发现；提供 `jsonschema` 校验、铁律 2 槽位禁词检查、高危动作强制 `confirm: true` 审计、L2 `adapter.py` AST 安全沙箱（禁网络/`subprocess`/`shell=True`/`torch`）及 `hassil.sample_intents` 跨插件句式冲突检测；提供 `inspect-window / scaffold / validate / test` 四合一 CLI、`plugins/PLUGIN_SPEC.md` 及 `.agents/skills/create-voice-plugin/SKILL.md`。
- **高危二次确认托管**：`Assembly` / `LivePipeline` / `main.py` 新增核心托管的 `needs_confirm` 状态（15 秒单次令牌 + 窗口 `context_token` 绑定，语音“确认/取消”或按钮确认；若确认前切窗则自动失效拒执行）。
- **首批插件**：将原有 4 项核心能力迁入 `plugins/core_system/`（L1），落地 `plugins/steam/`（L2，读本机 Steam 注册表与 `.vdf`/`.acf`，支持大屏开关、复用统一软件列表启动游戏并在未开 Steam 时自动拉起、硬件扫描码 `F12` 游戏内截图 + UIPI 提权提示、带二次确认的优雅关闭游戏及大屏基础导航）。未改变三条铁律与完全离线哲学，无哲学修订。

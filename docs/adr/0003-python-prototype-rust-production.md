# ADR-0003：Python 做逻辑原型，Rust 做生产宿主

- **状态**：已接受
- **日期**：2026-10-13
- **关联**：设计哲学 15（渐进式）、4（契约稳定）、测试策略（可移植性）

## 背景

需要在"快速验证逻辑/交互"与"最终分发（单文件、无运行时、性能、更好的音频/热键库）"之间取舍。团队已确定最终会重写为 Rust。

## 决策

- **Python 阶段**：实现并验证全部逻辑与端口，作为"逻辑原型 + 端口验证器"；**不投入重量级打包 / CI**（venv + `pytest` 跑通即可）。
- **Rust 阶段**：重写**宿主层**（OS / 音频 / 热键 / 打包），逻辑层尽量搬运而非重写。

## 理由

- 先用 Python 校验逻辑与延迟可行性，风险最低、迭代最快。
- 分层 + 端口设计使得"重写"= **换宿主层**，而非重写逻辑。
- 调参资产（阈值、prompt、索引）都在 config/data，重写不丢。

## 后果

- 正面：迭代快、风险前移；重写边界清晰、成本可控。
- 负面：存在"翻译损耗"（Python 特有写法泄漏到契约）。
- 缓解措施（强制）：
  1. 跨边界数据一律 **JSON/JSONL + `schema_version`**。
  2. 端口用**行为契约**描述，不用鸭子类型/装饰器写死。
  3. **`corpus/golden.jsonl` + 端口契约**作为重写唯一复用的验证资产，Rust 版跑同一套 L3–L7。
  4. Python 侧不过度打包，但强调上述可移植约束。

## Rust 侧对应选型（备忘）

| 能力 | Python | Rust |
|---|---|---|
| 音频 | sounddevice | `cpal` |
| 热键 / PTT | keyboard | `rdev` / `global-hotkey` |
| ASR/VAD/TTS | sherpa-onnx py 绑定 | sherpa-onnx C/Rust 绑定 |
| LLM | llama.cpp server | llama.cpp（HTTP + GBNF 不变） |
| Windows 集成 | pywin32 | `windows` crate |

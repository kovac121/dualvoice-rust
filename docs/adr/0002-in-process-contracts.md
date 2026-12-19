# ADR-0002：采用自研 in-process 契约，而非 Wyoming 网络协议

- **状态**：已接受
- **日期**：2026-10-13
- **关联**：设计哲学 3（最小依赖）、4（契约稳定）、14（松耦合可单测）

## 背景

语音助手管线常见两种边界：进程内接口，或采用 Home Assistant 的 **Wyoming 协议**（JSONL + PCM 的 peer-to-peer 协议）把各阶段拆成独立服务。

## 决策

采用**自研、进程内的契约与适配器接口**（`core/contracts.py` + `core/backends/base.py`），**不引入 Wyoming 网络协议**。

## 理由

- 本项目是**单机、单进程**应用，网络协议带来序列化/连接/进程管理成本，违背"最小依赖 / 最小驻留"。
- 自研 dataclass 契约更直接，便于 `warmup`、前缀缓存、取消等本机语义。
- Wyoming 的阶段划分（wake/asr/intent/handle/tts）仍是**重要设计参考**（见 `reuse.md`），只借思路不引依赖。

## 后果

- 正面：零网络开销、零额外依赖、调试简单、可在 VM 用假实现替换。
- 负面：若未来要拆多机 / 多卫星，需自行定义协议。
- 缓解：跨边界数据统一用 **JSON/JSONL + `schema_version`**，为将来可能的 IPC / Rust 宿主留路。

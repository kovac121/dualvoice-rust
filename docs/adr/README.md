# 架构决策记录（ADR）

| 编号 | 决策 | 状态 |
|---|---|---|
| [0001](0001-asr-vad-engine-sherpa-onnx.md) | ASR/VAD 采用 sherpa-onnx 单一底座 | 已接受 |
| [0002](0002-in-process-contracts.md) | 采用自研 in-process 契约，而非 Wyoming 协议 | 已接受 |
| [0003](0003-python-prototype-rust-production.md) | Python 做逻辑原型，Rust 做生产宿主 | 已接受 |

格式：`NNNN-标题.md`，含 背景 / 决策 / 理由 / 后果。重大且不易回退的决定应新增 ADR，而非重写旧的。

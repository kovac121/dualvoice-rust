# Third-Party Notices

This repository vendors or distributes prebuilt third-party components:

- **sherpa-onnx** (C API DLL, header, import library): Apache License 2.0  
  https://github.com/k2-fsa/sherpa-onnx
- **ONNX Runtime** (`onnxruntime.dll`): MIT License  
  https://github.com/microsoft/onnxruntime
- **Rust crates**: see `rust/Cargo.lock` and each crate's license; they are distributed under their respective licenses (MIT / Apache-2.0 / BSD-style etc.).
- **Runtime model weights** (shipped only in Release assets, not in Git):
  - `streaming-zipformer-bilingual-zh-en` — sherpa-onnx / icefall model
  - `kws-zh-en-3m` — sherpa-onnx keyword-spotting model
  - `silero_vad.onnx` — Silero VAD

Please refer to each upstream project for the exact license terms and attribution requirements.

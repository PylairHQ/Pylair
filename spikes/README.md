# Spikes

Throwaway evidence projects. They are kept so decision records can cite
reproducible probes; they are not product code and are not a supported
public surface.

- `b0-blobs`: tested custom blob URI serving, range responses, ownership and origin attribution; fed decision 0010.
- `i0-llamacpp`: bundled `llama-server` as binary units (CPU/Vulkan/Metal/CUDA), model-manager GGUF fetch, streamed completion through the bridge; fed decision 0016.
- `m0-packaging`: tested bundled python-build-standalone plus a uv-locked environment in installers; fed decision 0001.
- `m9-models`: tested TLS trust, byte-range locking and rehash cost for model downloads; fed decision 0009.
- `p0-pydantic`: tested Pydantic v2 detection, schema sources, wire behavior and validation cost; fed decision 0012.
- `t0-torch`: measured CPU-torch packaging on all three OSes (explicit PyTorch index through `uv export`, installer sizes, cold imports, prune candidates); fed decision 0016a.
- `u0-updater`: tested signed bundle updates and the readiness-gated rollback watchdog; fed decision 0011.
- `w0-wrap`: tested Gradio, Streamlit and command apps under the supervisor in native webviews; fed decision 0003.

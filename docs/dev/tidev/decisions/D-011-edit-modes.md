# D-011 统一编辑工具与模式解析

## 状态

Accepted (2026-12-08)

## 背景

tidev 原有三个文件编辑工具：`edit`（old/new 文本替换）、`apply_patch`（codex patch 格式）、
`write`（整文件写）。模型 id 匹配逻辑（`ActiveModel::use_apply_patch`）决定 GPT 系模型
收 `apply_patch`、其余模型收 `edit`/`write`，工具面随模型分支变化。

omp 的 `edit` crate 提供了统一引擎：五个模式（replace / patch / apply_patch / hashline /
sloppy）共享 session、store、streaming preview 与 host writer；模式在运行时解析，
而非编译期按模型 id 选工具。

## 决策

1. **统一工具**：`edit` 一个工具承载五个模式；`apply_patch` 模式将 wire 名改为
   `apply_patch`，其余模式保持 `edit`。`write` 保持独立工具。
2. **模式解析**（`tidev-core/src/edit_mode.rs`，移植 omp `resolveEditMode`）：
   env `TIDEV_EDIT_MODE` → `edit.model_variants`（最长 pattern 命中）→ `edit.mode`
   → hashline 兼容回落（kimi/mimo/minimax/deepseek/stepfun/codex-spark/glm-flash-5.3/
   qwen-3.8 回落 replace）。`edit.mode = none` 移除工具。默认 hashline。
3. **引擎落位**：omp-edit 全量拷入 `tidev-tools/src/builtin/edit/`（不新开 crate）：
   ModeEngine ×5、Session（含流式 preview）、EditStore（标签/LRU/剪贴板/no-op 守卫）、
   stream_json、fuzzy、text、notebook、ast 子集、grammars、path_policy；
   `omp_xfs` 以 `edit/xfs.rs`（globset）替代，`omp_ast` 以 `edit/ast/` 子集替代。
4. **模型 id 匹配移除**：`use_apply_patch` 删除；`definitions_for_model` /
   `code_mode_catalog` 改为按解析模式 push edit 定义。
5. **read 工具**：参数改名 `path`；文本读取登记 EditStore 快照并在 `<path>` 中输出
   `rel#TAG`，hashline 编辑以此锚定已读行。
6. **每会话 store**：`ToolRegistry.edit_stores: HashMap<SessionId, Arc<Mutex<EditStore>>>`；
   `ToolContext` 携带 `edit_mode` 与 `edit_store`。
7. **工具链**：`rust-toolchain.toml` 钉 nightly（wasmtime-c-api-impl 需要 cmake 与
   tree-sitter wasm 特性）；`tidev-tools` 的 `wasm` 特性默认开启。

## 后果

- 工具 schema 随模式变化：replace `{path, old_string, new_string, replace_all?}`；
  patch `{path, edits[]}`；apply_patch/hashline/sloppy `{input}`。
- edit 结果文本为 session apply 的渲染文本（`ApplyOutcome.text`）；TUI/ACP/Web
  渲染收敛为单路径。
- 设置面新增 `edit.mode` 与 `edit.model_variants`（`tidev_config::EditConfig`）。
// The compaction package's barrel: what a caller importing `core/compaction/index.ts` gets.
//
// The original's barrel re-exports three modules. Two of them need `dpi-ai`'s dispatch facade and are
// excluded from this crate (`docs/STATUS.md`, [`crate::EXCLUDED`]):
//
//   * `compaction.ts` calls `completeSimple` and `retryAssistantCall`, and reads
//     `session-manager.ts`'s projection types.
//   * `branch-summarization.ts` calls `completeSummarization`, which is in `compaction.ts`.
//
// What is left is `utils.ts`, which is text and set arithmetic over the message model and has no
// model call in it. So this module re-exports that half under the names the original's importers
// use. The two absent modules are named here rather than omitted, because a caller following the
// original's `from "./compaction/index.ts"` needs to know which of its exports exist.

pub use super::utils::{
    FileLists, FileOperations, SUMMARIZATION_SYSTEM_PROMPT, compute_file_lists, create_file_ops,
    extract_file_ops_from_message, format_file_operations, serialize_conversation,
};

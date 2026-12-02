// The limits the sandbox enforces, and the values that are part of its contract.
//
// Two of these live in JavaScript because the prelude has to enforce them where the script runs:
// the output limits and the store limits decide inside the VM (a script that catches the
// `RangeError` must not be able to keep printing), so `prelude.js` carries their numbers and these
// constants assert they agree. Memory, stack and wall clock are engine and host limits and live
// here only.

/// Characters of text and base64 image data one script may produce.
pub const MAX_OUTPUT_CHARS: usize = 16 * 1024 * 1024;

/// Items one script may produce, which covers loops that print empty strings.
pub const MAX_OUTPUT_ITEMS: usize = 100_000;

/// Characters of JSON one `store()` value may hold.
pub const MAX_STORE_VALUE_CHARS: usize = 256 * 1024;

/// Characters of JSON all `store()` values together may hold.
pub const MAX_STORE_TOTAL_CHARS: usize = 1024 * 1024;

/// Default execution deadline, matching the original's `DEFAULT_TIMEOUT_MS`.
pub const DEFAULT_TIMEOUT_MS: u64 = 300_000;

/// QuickJS's stack guard, in bytes.
///
/// The original caps it at 512 KiB because its wasm frames share the host thread's native stack (the
/// inline sandbox lowers it to 256 KiB on Node's 1 MB main thread), and at 256 KiB it overflows after
/// 1089 frames of `function dive() { depth++; dive() }`.
///
/// A native build's frames are larger: 512 KiB gives 775 frames, so this guard is 2 MiB, which gives
/// about 1550 - the same order, and comfortably past the depth a script needs to reach. Recursion
/// depth is therefore not identical to the original's; the oracle records the assertion the original
/// makes (`depth > 1000`), not the count, because the count is a property of the build.
pub const MAX_STACK_SIZE: usize = 2 * 1024 * 1024;

/// Stack size of the interpreter thread. The QuickJS guard has to trip before this runs out, which
/// it does at 512 KiB of JS frames against 8 MiB of native stack.
pub const INTERPRETER_STACK_BYTES: usize = 8 * 1024 * 1024;

/// The name QuickJS reports for the script, which is what stack frames point at.
pub const SCRIPT_FILENAME: &str = "codemode.js";

/// The name the prelude is evaluated under. Frames that mention it are dropped from reported stacks.
pub const PRELUDE_FILENAME: &str = "codemode-prelude.js";

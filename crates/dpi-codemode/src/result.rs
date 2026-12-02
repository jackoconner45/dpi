// The result of one execution, in the shape the caller consumes.
//
// `ok: true` carries the script's return value after a JSON round trip; `ok: false` carries an
// [`ExecutionError`]. Both keep the output and call records produced before the end, which is what
// lets a failed script still show what it printed.

use serde::Serialize;
use serde_json::Value;

use crate::error::ExecutionError;
use crate::output::{CallRecord, ContentItem, OutputItem, StoreWrites};

/// A finished execution.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum ExecutionResult {
    /// The script returned, exited, or resolved.
    Ok {
        /// The value the script returned, after a JSON round trip; `None` for `undefined`.
        value: Option<Value>,
        /// Everything the script printed or attached, in order.
        output: Vec<OutputItem>,
        /// Every tool call, in the order the script made them.
        calls: Vec<CallRecord>,
        /// The store keys the script changed.
        store_writes: StoreWrites,
    },
    /// The script failed.
    Err {
        /// Why it failed.
        error: ExecutionError,
        /// Output produced before the failure.
        output: Vec<OutputItem>,
        /// Tool calls made before the failure.
        calls: Vec<CallRecord>,
    },
}

impl ExecutionResult {
    /// Whether the script completed successfully.
    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Ok { .. })
    }

    /// The return value, or `None` for a failure or an `undefined` return.
    pub fn value(&self) -> Option<&Value> {
        match self {
            Self::Ok { value, .. } => value.as_ref(),
            Self::Err { .. } => None,
        }
    }

    /// The output items produced, also for a failed execution.
    pub fn output(&self) -> &[OutputItem] {
        match self {
            Self::Ok { output, .. } | Self::Err { output, .. } => output,
        }
    }

    /// The call records, also for a failed execution.
    pub fn calls(&self) -> &[CallRecord] {
        match self {
            Self::Ok { calls, .. } | Self::Err { calls, .. } => calls,
        }
    }

    /// The error, for a failed execution.
    pub fn error(&self) -> Option<&ExecutionError> {
        match self {
            Self::Ok { .. } => None,
            Self::Err { error, .. } => Some(error),
        }
    }

    /// The store writes, for a successful execution.
    pub fn store_writes(&self) -> Option<&StoreWrites> {
        match self {
            Self::Ok { store_writes, .. } => Some(store_writes),
            Self::Err { .. } => None,
        }
    }

    /// The content blocks a model is shown: the output in order, then the return value as JSON text
    /// when it is not `undefined`, or the error's stack when the script failed.
    ///
    /// This is the mapping the original's agent integration documents, and the reason `stack` has to
    /// be right: it is the text the model reads on failure.
    pub fn model_content(&self) -> Vec<ContentItem> {
        let mut content: Vec<ContentItem> = self.output().iter().map(OutputItem::content).collect();
        match self {
            Self::Ok { value, .. } => {
                if let Some(value) = value {
                    content.push(ContentItem::Text {
                        text: crate::js_json::stringify(value),
                    });
                }
            }
            Self::Err { error, .. } => content.push(ContentItem::Text {
                text: error.stack.clone().unwrap_or_else(|| error.message.clone()),
            }),
        }
        content
    }
}

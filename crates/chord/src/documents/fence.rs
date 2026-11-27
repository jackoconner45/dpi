// The seal fence: the token an attempt, a job run's invocation or the object itself hands its
// transactions. Once sealed, new transactions under it are refused `released` and the one holding the
// line is discarded.
//
// The original is `src/documents/fence.ts`. A token is sealed once and never unsealed; it is shared, so
// every clone seals together.

use std::cell::Cell;
use std::rc::Rc;

/// One seal token; sealed once, never unsealed.
#[derive(Clone, Default)]
pub struct SealToken {
    sealed: Rc<Cell<bool>>,
}

impl SealToken {
    /// An unsealed token.
    pub fn new() -> SealToken {
        SealToken::default()
    }

    /// Whether work under this token is refused.
    pub fn sealed(&self) -> bool {
        self.sealed.get()
    }

    /// Seals the token; [`crate::documents::Documents::fence`] seals it for an attempt.
    pub fn seal(&self) {
        self.sealed.set(true);
    }
}

impl std::fmt::Debug for SealToken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SealToken")
            .field("sealed", &self.sealed())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_seals_once_and_every_clone_sees_it() {
        let token = SealToken::new();
        let other = token.clone();
        assert!(!token.sealed());
        token.seal();
        assert!(token.sealed());
        // The clone shares the flag: sealing is not undone by dropping one holder.
        assert!(other.sealed());
        other.seal();
        assert!(token.sealed());
    }
}

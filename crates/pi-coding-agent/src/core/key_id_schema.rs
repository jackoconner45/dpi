// Key identifier JSON Schema, ported from `core/key-id-schema.ts`.

use std::sync::OnceLock;

use crate::typebox::{Schema, StringPattern};

/// JSON Schema matching a `KeyId` string (`ctrl+shift+a`, `enter`, etc.).
#[must_use]
pub fn key_id_schema() -> &'static Schema {
    static SCHEMA: OnceLock<Schema> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        Schema::patterned(StringPattern::NoSlashNonEmpty)
            .described("Key identifier with optional ctrl, shift, alt, or super modifiers.")
    })
}

/// Schema accepting either a single `KeyId` or an array of `KeyId`s.
#[must_use]
pub fn keybinding_value_schema(description: Option<&'static str>) -> Schema {
    let schema = Schema::union(vec![
        key_id_schema().clone(),
        Schema::array(key_id_schema().clone()),
    ]);
    match description {
        Some(desc) => schema.described(desc),
        None => schema,
    }
}

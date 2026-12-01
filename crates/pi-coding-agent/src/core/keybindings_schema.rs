// Keybindings configuration JSON Schema, ported from `core/keybindings-schema.ts`.

use std::sync::OnceLock;

use crate::core::key_id_schema::keybinding_value_schema;
use crate::core::keybindings::{NodePlatform, keybindings};
use crate::resolve_config_value::EnvValues;
use crate::typebox::{Schema, optional};

/// Full JSON Schema for `keybindings.json`.
#[must_use]
pub fn keybindings_schema() -> &'static Schema {
    static SCHEMA: OnceLock<Schema> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        let mut props = vec![optional("$schema", Schema::string())];
        let defs = keybindings(NodePlatform::Linux, &EnvValues::new());
        for (id, def) in defs {
            let static_id: &'static str = Box::leak(id.into_boxed_str());
            let static_desc = def
                .description
                .map(|d| Box::leak(d.into_boxed_str()) as &'static str);
            props.push(optional(static_id, keybinding_value_schema(static_desc)));
        }
        Schema::open_object(props)
    })
}

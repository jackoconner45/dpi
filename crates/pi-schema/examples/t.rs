use pi_schema::*;

fn show(label: &str, schema_text: &str, value_text: &str) {
    let schema = JsonSchema::from(json::parse(schema_text).unwrap());
    let value = json::parse(value_text).unwrap();
    match compile(schema, &CompileOptions::new()) {
        Ok(validator) => println!(
            "{label}: check={} errors={:?}",
            validator.check(&value),
            validator.errors(&value)
        ),
        Err(error) => println!("{label}: compile error {error}"),
    }
}

fn main() {
    show(
        "examples",
        "{\"examples\":[{\"type\":\"string\"}],\"$ref\":\"#/examples/0\"}",
        "\"x\"",
    );
    show(
        "relptr",
        "{\"prefixItems\":[{\"type\":\"integer\"},{\"$ref\":\"#/prefixItems/0\"}]}",
        "[1,2]",
    );
}

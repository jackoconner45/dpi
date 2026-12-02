fn main() {
    for text in ["name: broken\n  bad: indentation\n", "name: [unclosed\n"] {
        match dpi_coding_agent::utils::yaml::parse_yaml(text) {
            Ok(v) => println!("ok {:?}", v.to_json_text()),
            Err(e) => println!("err {}", e),
        }
    }
}

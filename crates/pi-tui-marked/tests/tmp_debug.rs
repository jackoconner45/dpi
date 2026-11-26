#[test]
fn debug_inline() {
    let l = pi_tui_marked::Lexer::new(Default::default(), Default::default(), &[]);
    println!("{:#?}", l.lex_inline_for_debug("a\nb"));
}

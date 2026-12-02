// The canonical JSON projection of a token tree.
//
// marked's tokens are plain objects, and the fixture holds them as `JSON.stringify` wrote them, so
// the comparison is only meaningful if the port writes the same key set. Each token's projection
// below mirrors the object literal that builds it in `src/Tokenizer.ts`: a key marked always sets
// is always present, a key it sets to `null` is `null`, and a key it omits (because the value was
// `undefined`) is absent.

use dpi_tui_marked::{
    Align, CodeBlockStyle, Delimited, Html, Link, LinkTarget, Table, TableCell, Text, Title, Token,
    TokenTree,
};
use serde_json::{Map, Value, json};

/// A whole tree: its tokens and its link table.
pub fn tree(tree: &TokenTree) -> Value {
    let mut links = Map::new();
    for (tag, target) in &tree.links {
        links.insert(tag.clone(), link_target(target));
    }
    json!({
        "tokens": tree.tokens.iter().map(token).collect::<Vec<_>>(),
        "links": Value::Object(links),
    })
}

fn link_target(target: &LinkTarget) -> Value {
    let mut entry = Map::new();
    entry.insert("href".to_string(), json!(target.href));
    if let Some(title) = &target.title {
        entry.insert("title".to_string(), json!(title));
    }
    Value::Object(entry)
}

/// One token, with the keys marked writes for its `type`.
pub fn token(token: &Token) -> Value {
    let mut map = Map::new();
    map.insert("type".to_string(), json!(token.type_name()));
    match token {
        Token::Space(space) => {
            map.insert("raw".to_string(), json!(space.raw));
        }
        Token::Code(code) => {
            map.insert("raw".to_string(), json!(code.raw));
            if code.code_block_style == Some(CodeBlockStyle::Indented) {
                map.insert("codeBlockStyle".to_string(), json!("indented"));
            }
            if let Some(lang) = &code.lang {
                map.insert("lang".to_string(), json!(lang));
            }
            map.insert("text".to_string(), json!(code.text));
        }
        Token::Heading(heading) => {
            map.insert("raw".to_string(), json!(heading.raw));
            map.insert("depth".to_string(), json!(heading.depth));
            map.insert("text".to_string(), json!(heading.text));
            map.insert("tokens".to_string(), children(&heading.tokens));
        }
        Token::Hr(hr) => {
            map.insert("raw".to_string(), json!(hr.raw));
        }
        Token::Blockquote(blockquote) => {
            map.insert("raw".to_string(), json!(blockquote.raw));
            map.insert("tokens".to_string(), children(&blockquote.tokens));
            map.insert("text".to_string(), json!(blockquote.text));
        }
        Token::List(list) => {
            map.insert("raw".to_string(), json!(list.raw));
            map.insert("ordered".to_string(), json!(list.ordered));
            map.insert(
                "start".to_string(),
                match list.start {
                    Some(start) => json!(start),
                    None => json!(""),
                },
            );
            map.insert("loose".to_string(), json!(list.loose));
            map.insert("items".to_string(), children(&list.items));
        }
        Token::ListItem(item) => {
            map.insert("raw".to_string(), json!(item.raw));
            map.insert("task".to_string(), json!(item.task));
            map.insert("loose".to_string(), json!(item.loose));
            map.insert("text".to_string(), json!(item.text));
            map.insert("tokens".to_string(), children(&item.tokens));
            if let Some(checked) = item.checked {
                map.insert("checked".to_string(), json!(checked));
            }
        }
        Token::Html(html) => {
            html_keys(&mut map, html);
        }
        Token::Paragraph(paragraph) => {
            map.insert("raw".to_string(), json!(paragraph.raw));
            map.insert("text".to_string(), json!(paragraph.text));
            map.insert("tokens".to_string(), children(&paragraph.tokens));
        }
        Token::Text(text) => {
            text_keys(&mut map, text);
        }
        Token::Def(def) => {
            map.insert("tag".to_string(), json!(def.tag));
            map.insert("raw".to_string(), json!(def.raw));
            map.insert("href".to_string(), json!(def.href));
            if let Some(title) = &def.title {
                map.insert("title".to_string(), json!(title));
            }
        }
        Token::Table(table) => {
            table_keys(&mut map, table);
        }
        Token::Checkbox(checkbox) => {
            map.insert("raw".to_string(), json!(checkbox.raw));
            map.insert("checked".to_string(), json!(checkbox.checked));
        }
        Token::Escape(escape) => {
            map.insert("raw".to_string(), json!(escape.raw));
            map.insert("text".to_string(), json!(escape.text));
        }
        Token::Link(link) => {
            link_keys(&mut map, link);
        }
        Token::Image(image) => {
            map.insert("raw".to_string(), json!(image.raw));
            map.insert("href".to_string(), json!(image.href));
            title_key(&mut map, &image.title);
            map.insert("text".to_string(), json!(image.text));
            map.insert("tokens".to_string(), children(&image.tokens));
        }
        Token::Strong(delimited) | Token::Em(delimited) | Token::Del(delimited) => {
            delimited_keys(&mut map, delimited);
        }
        Token::Codespan(codespan) => {
            map.insert("raw".to_string(), json!(codespan.raw));
            map.insert("text".to_string(), json!(codespan.text));
        }
        Token::Br(br) => {
            map.insert("raw".to_string(), json!(br.raw));
        }
        Token::Extension(extension) => {
            map.insert("raw".to_string(), json!(extension.raw));
            map.insert("text".to_string(), json!(extension.text));
            if let Some(pending) = extension.pending {
                map.insert("pending".to_string(), json!(pending));
            }
        }
    }
    // `type` is first above because every object literal starts with it; the rest follow.
    Value::Object(map)
}

fn children(tokens: &[Token]) -> Value {
    Value::Array(tokens.iter().map(token).collect())
}

fn html_keys(map: &mut Map<String, Value>, html: &Html) {
    if let Some(in_link) = html.in_link {
        map.insert("inLink".to_string(), json!(in_link));
    }
    if let Some(in_raw_block) = html.in_raw_block {
        map.insert("inRawBlock".to_string(), json!(in_raw_block));
    }
    map.insert("block".to_string(), json!(html.block));
    if let Some(pre) = html.pre {
        map.insert("pre".to_string(), json!(pre));
    }
    map.insert("raw".to_string(), json!(html.raw));
    map.insert("text".to_string(), json!(html.text));
}

fn text_keys(map: &mut Map<String, Value>, text: &Text) {
    map.insert("raw".to_string(), json!(text.raw));
    map.insert("text".to_string(), json!(text.text));
    if let Some(escaped) = text.escaped {
        map.insert("escaped".to_string(), json!(escaped));
    }
    if let Some(tokens) = &text.tokens {
        map.insert("tokens".to_string(), children(tokens));
    }
}

fn table_keys(map: &mut Map<String, Value>, table: &Table) {
    map.insert("raw".to_string(), json!(table.raw));
    map.insert(
        "header".to_string(),
        Value::Array(table.header.iter().map(cell).collect()),
    );
    map.insert(
        "align".to_string(),
        Value::Array(
            table
                .align
                .iter()
                .map(|align| align_value(*align))
                .collect(),
        ),
    );
    map.insert(
        "rows".to_string(),
        Value::Array(
            table
                .rows
                .iter()
                .map(|row| Value::Array(row.iter().map(cell).collect()))
                .collect(),
        ),
    );
}

fn cell(cell: &TableCell) -> Value {
    json!({
        "text": cell.text,
        "tokens": children(&cell.tokens),
        "header": cell.header,
        "align": align_value(cell.align),
    })
}

fn align_value(align: Option<Align>) -> Value {
    match align {
        Some(Align::Left) => json!("left"),
        Some(Align::Center) => json!("center"),
        Some(Align::Right) => json!("right"),
        None => Value::Null,
    }
}

fn link_keys(map: &mut Map<String, Value>, link: &Link) {
    map.insert("raw".to_string(), json!(link.raw));
    map.insert("href".to_string(), json!(link.href));
    title_key(map, &link.title);
    map.insert("text".to_string(), json!(link.text));
    map.insert("tokens".to_string(), children(&link.tokens));
}

/// `title`, which is absent on an autolink, `null` on a link with no title, else the string.
fn title_key(map: &mut Map<String, Value>, title: &Title) {
    match title {
        Title::Omitted => {}
        Title::Null => {
            map.insert("title".to_string(), Value::Null);
        }
        Title::Text(text) => {
            map.insert("title".to_string(), json!(text));
        }
    }
}

fn delimited_keys(map: &mut Map<String, Value>, delimited: &Delimited) {
    map.insert("raw".to_string(), json!(delimited.raw));
    map.insert("text".to_string(), json!(delimited.text));
    map.insert("tokens".to_string(), children(&delimited.tokens));
}

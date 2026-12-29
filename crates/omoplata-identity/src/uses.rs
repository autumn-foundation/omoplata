//! `use` declarations. They are no [definitions](crate::Definition): they have no
//! body and no identity of their own, only the names they bring in.

use tree_sitter::{Node, Parser, Tree};

use crate::error::IdentityError;

/// A top-level `use` declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UseDeclaration {
    /// Where it is, from its visibility to its `;`.
    pub byte_range: std::ops::Range<usize>,
    /// What it imports from: the path before the `{`, `*` or `as`, or the whole
    /// path if it has none of them. With the visibility, without spaces and `r#`.
    pub source: String,
    /// The names it brings in, without `r#`. A `*` brings in none that can be told here.
    pub names: Vec<String>,
}

/// The `use` declarations at the top level of `source`, in order.
///
/// # Errors
///
/// [`IdentityError`] if the grammar cannot be loaded or nothing was parsed.
pub fn use_declarations(source: &str) -> Result<Vec<UseDeclaration>, IdentityError> {
    let tree = parse(source)?;
    let root = tree.root_node();
    let mut cursor = root.walk();
    let out = root
        .named_children(&mut cursor)
        .filter(|node| node.kind() == "use_declaration" && !node.has_error())
        .filter_map(|node| declaration(node, source))
        .collect();
    Ok(out)
}

/// Where the text that is about the whole file or module ends: its `#!` line,
/// inner attributes and inner doc comments. 0 if it has none.
///
/// # Errors
///
/// [`IdentityError`] if the grammar cannot be loaded or nothing was parsed.
pub fn header_end(source: &str) -> Result<usize, IdentityError> {
    let tree = parse(source)?;
    let root = tree.root_node();
    let mut cursor = root.walk();
    let is_inner = |node: &Node| match node.kind() {
        "shebang" | "inner_attribute_item" => true,
        "line_comment" | "block_comment" => {
            let text = source.get(node.byte_range()).unwrap_or_default();
            text.starts_with("//!") || text.starts_with("/*!")
        }
        _ => false,
    };
    let inner = root.named_children(&mut cursor).filter(is_inner);
    Ok(inner.last().map_or(0, |node| node.end_byte()))
}

/// `at`, or the start of the top-level comment, attribute or item it is inside of.
///
/// # Errors
///
/// [`IdentityError`] if the grammar cannot be loaded or nothing was parsed.
pub fn outside_of_nodes(source: &str, at: usize) -> Result<usize, IdentityError> {
    let tree = parse(source)?;
    let root = tree.root_node();
    let mut cursor = root.walk();
    let around = root
        .children(&mut cursor)
        .find(|node| node.start_byte() < at && at < node.end_byte());
    Ok(around.map_or(at, |node| node.start_byte()))
}

fn parse(source: &str) -> Result<Tree, IdentityError> {
    let mut parser = Parser::new();
    let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
    parser
        .set_language(&language)
        .map_err(|e| IdentityError::Grammar(e.to_string()))?;
    parser.parse(source, None).ok_or(IdentityError::Parse)
}

fn declaration(node: Node, source: &str) -> Option<UseDeclaration> {
    let argument = node.child_by_field_name("argument")?;
    let end = match argument.kind() {
        "use_list" => argument.start_byte(),
        "scoped_use_list" => argument.child_by_field_name("list")?.start_byte(),
        "use_as_clause" => argument.child_by_field_name("path")?.end_byte(),
        _ => argument.end_byte(),
    };
    let mut names = Vec::new();
    collect(argument, None, source, &mut names);
    names.retain(|name| name != "_");
    Some(UseDeclaration {
        byte_range: node.byte_range(),
        source: source
            .get(node.start_byte()..end)?
            .split_whitespace()
            .collect::<String>()
            .replace("r#", ""),
        names,
    })
}

/// The names `node` binds. `parent` is what a `self` in a list stands for.
fn collect(node: Node, parent: Option<&str>, source: &str, out: &mut Vec<String>) {
    let text = |n: Node| {
        let text = source.get(n.byte_range()).unwrap_or_default();
        text.trim_start_matches("r#").to_owned()
    };
    match node.kind() {
        "identifier" | "crate" | "super" => out.push(text(node)),
        "self" => out.push(parent.map_or_else(|| text(node), str::to_owned)),
        "scoped_identifier" => out.extend(node.child_by_field_name("name").map(text)),
        "use_as_clause" => out.extend(node.child_by_field_name("alias").map(text)),
        "scoped_use_list" => {
            let path = node.child_by_field_name("path");
            let last = path.map(|p| text(p.child_by_field_name("name").unwrap_or(p)));
            if let Some(list) = node.child_by_field_name("list") {
                collect(list, last.as_deref(), source, out);
            }
        }
        "use_list" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                collect(child, parent, source, out);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources_and_names() {
        let read = |text: &str| {
            let all = use_declarations(text).unwrap();
            assert_eq!(all.len(), 1, "{text}");
            assert_eq!(&text[all[0].byte_range.clone()], text);
            (all[0].source.clone(), all[0].names.join(" "))
        };
        let cases = [
            ("use a::b;", "usea::b", "b"),
            ("use a;", "usea", "a"),
            ("pub use a::{b, c as d};", "pubusea::", "b d"),
            (
                "pub(crate) use a::\n{self, b::{c, self}};",
                "pub(crate)usea::",
                "a c b",
            ),
            ("use a::b as c;", "usea::b", "c"),
            ("use a::b as _;", "usea::b", ""),
            ("use a::*;", "usea::*", ""),
            ("use {a, b::c};", "use", "a c"),
            ("use crate::a::B;", "usecrate::a::B", "B"),
            // `r#a` and `a` are one name.
            ("use r#a::r#B;", "usea::B", "B"),
            ("use a::{r#b::{self}, c as r#d};", "usea::", "b d"),
        ];
        for (text, source, names) in cases {
            assert_eq!(read(text), (source.to_owned(), names.to_owned()), "{text}");
        }
    }

    #[test]
    fn the_header_ends_after_what_is_about_the_file() {
        let end = |text: &str| text[..header_end(text).unwrap()].trim_end().to_owned();
        for header in ["#![a]", "//! d", "/*! d */", "#!/bin/x\n#![a(\n  b\n)]"] {
            let text = format!("{header}\n// c\n#[b]\nuse a::b;\n");
            assert_eq!(end(&text), header);
        }
        assert_eq!(end("/// d\n// c\n#[b]\nuse a::b;\n"), "");
        assert_eq!(end("mod m {\n    #![a]\n}\n"), "");
    }

    #[test]
    fn a_place_inside_a_comment_moves_to_its_start() {
        let text = "// a\n/* b\n\nc */\nuse a::b;\n";
        assert_eq!(outside_of_nodes(text, 10).unwrap(), 5);
        for at in [0, 5, text.find("use").unwrap(), text.len()] {
            assert_eq!(outside_of_nodes(text, at).unwrap(), at);
        }
    }

    #[test]
    fn only_the_top_level_counts() {
        let text =
            "// use x::y;\nmod m { use a::b; }\nfn f() { use c::d; }\n#[cfg(t)]\nuse e::f;\n";
        let all = use_declarations(text).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].names, ["f"]);
    }
}
